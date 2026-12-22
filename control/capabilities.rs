use crate::model::{OPERATIONS, Request};
use crate::platform::{CURRENT, Platform, Support, support};
use serde_json::{Value, json};

/// `operations` lists every registered operation on every platform;
/// `supportedOperations` names the ones this build's `platform` runs, always
/// a subset of the `operations` names so each has a schema there. The
/// `capabilities` listing itself is in neither, as before.
pub fn describe() -> Value {
    let supported: Vec<_> = OPERATIONS
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| support(CURRENT, name) == Support::Supported)
        .collect();
    json!({"operations": OPERATIONS.iter().map(|(name, mutation)| operation(name, *mutation)).collect::<Vec<_>>(),
        "platform": CURRENT.name(), "supportedOperations": supported,
        "formats": ["json", "ndjson"], "schemaVersion": 1,
        "invocation": "hamn --headless <operation> [name] [arguments]",
        "confirmation": "Mutations require explicit targets and --yes. TUI always confirms the target and impact.",
        "cancellation": "Timeout and cancellation do not undo accepted mutations; uncertain mutation results use outcomeUnknown."})
}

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
            json!({"type":"boolean", "const":true}),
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
                json!({"type":"string", "minLength":1, "maxLength":63, "pattern":"^[A-Za-z0-9._-]+$", "not":{"enum":["cache",".",".."]}})
            } else {
                json!({"type":"string", "minLength":1, "maxLength":63, "pattern":"^[A-Za-z0-9_-]+$", "not":{"const":"cache"}})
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
        && !(platform == Platform::Wsl && action == "start") {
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
            json!({"type":"string", "minLength":1, "description":"Definition file: one YAML document with apiVersion hamn/v1, metadata.name equal to profile, and kind Profile (a Docker VM: spec holds the config.yaml settings, and omitted keys take their defaults) or Service (a VM that runs one image and sleeps when unused: vm schema shows its spec and an example); a regular file of at most 65536 bytes, standard input is not read"}),
            true,
        );
        add(
            "dry-run",
            json!({"type":"boolean", "default":false, "description":"Report the action and the changes without writing; no --yes required; the VM and the image of a service are not looked at. warnings says when a service would lose its root disk or be refused"}),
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
            json!({"type":"boolean", "default":false, "description":"Permanently delete the profile with every disk, its settings and everything in the VM instead of hiding it; a profile that does not exist is reported as alreadyAbsent"}),
            false,
        );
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
            json!({"type":"integer", "minimum": i32::from(vm_logs), "maximum":10000, "default":200}),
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
        arguments["else"] = json!({"required":["yes"]});
    }
    let mut operation = json!({"name":name, "mutates":mutation, "impact":request.impact_for(platform),
        "arguments":arguments,
        "output": if request.streams_logs() {"ndjson log events followed by a result"} else {"json result; ndjson snapshots with --watch"}});
    if platform == Platform::MacVm && let Some(impact) = request.service_impact() {
        operation["serviceImpact"] = impact.into();
    }
    operation
}

#[cfg(test)]
mod platform {
    use super::*;
    use crate::platform::Platform::*;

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
                assert_eq!(required, &[json!("profile"), json!("file")]);
            }
            // The definition file and the dry run belong to vm apply alone.
            for flag in ["file", "dry-run"] {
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
