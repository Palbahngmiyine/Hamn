# Hamn

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/branding/hamn-icon.svg">
  <img src="assets/branding/hamn-icon-on-light.svg" alt="Hamn" width="100">
</picture>

[한국어](README.ko.md)

----

Hamn manages a Linux VM, its Docker Engine, and external Kubernetes clusters
from one macOS executable. Run `hamn` for the terminal interface or
use `hamn --headless` for headless automation.

----

## Requirements

- Apple Silicon Mac with macOS 13 or later.
- Container images built for `linux/arm64`. The guest image has no amd64
  emulation (Rosetta or qemu), so a `linux/amd64` image does not run.

TUI container browsing requires Docker CLI; Kubernetes browsing requires kubectl.
Docker Desktop is not required.

## Install

```sh
curl -fsSL --proto '=https' --tlsv1.2 \
  https://github.com/Palbahngmiyine/Hamn/releases/latest/download/install.sh \
  | /bin/bash
```

It downloads Hamn and its Linux guest image, verifies both, and installs the
`hamn` command in `~/.local/bin`. Update later with `hamn upgrade`.

## Getting started

```sh
hamn
hamn --headless vm create --profile work --cpu 4 --memory 4 --yes
hamn --headless vm start --profile work --yes
export DOCKER_HOST="unix://$HOME/.hamn/work/docker.sock"
docker compose up -d
```

`hamn --headless capabilities` lists every headless operation.

## Check VM resources by agent workspace

On macOS, run the first command from an agent's working directory to get
matching profiles as JSON. The second lists all profiles and the third
shows just the `work` profile.

```sh
hamn --headless vm access --workspace .
hamn --headless vm access
hamn --headless vm access --profile work
```

In Containers, press **A** to compare workspaces, profiles, VM state and
configured CPU, memory and disk capacity. Press **/** to filter, **Enter**
for shared paths, write settings and Docker resources, **R** to refresh
and **Esc** to go back.
You can also narrow the view with `:vm access --workspace .`.

- `--workspace` accepts the current directory (`.`) or an absolute path.
  It also works in subdirectories. If no profiles match, `data` is an
  empty array. A `match` of `workspace` means the path
  and filesystem identity recorded by `vm up` still match. A `sharedDirectory`
  match means an ordinary profile is configured to share the path.
  Unconfirmed records, including a directory replaced at the same path,
  appear as `unverified` in the full list.
- `sharedDirectories` and VM capacities come from saved settings. Live
  mounts and free capacity may differ. `resources` lists Docker containers,
  images, volumes and networks. A skipped query returns `null`, an empty
  list returns `[]`, and failed reads have codes in `resources.errors`.

The query never starts or reclaims a VM. It runs as the calling user and
does not check individual agent identities or permission to make changes.
Agents using the same directory cannot be distinguished.

## Development

Building Hamn from source needs Apple Silicon macOS 13+, Apple command-line
developer tools, and the Rust toolchain in `rust-toolchain.toml`.

## Security

Report vulnerabilities as described in [SECURITY.md](SECURITY.md).

## License

Hamn is licensed under the [MIT License](LICENSE).
