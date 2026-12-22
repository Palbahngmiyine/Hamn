# Hamn

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/branding/hamn-icon.svg">
  <img src="assets/branding/hamn-icon-on-light.svg" alt="Hamn" width="100">
</picture>

[한국어](README.ko.md)

----

Hamn manages a Linux VM and its Docker Engine on macOS. On Linux and
Windows it connects to an existing Docker Engine. All three builds can
use external Kubernetes clusters. Run `hamn` for the terminal interface or
use `hamn --headless` for headless automation.

----

## macOS requirements

- Apple Silicon Mac with macOS 13 or later.
- Container images built for `linux/arm64`. The guest image has no amd64
  emulation (Rosetta or qemu), so a `linux/amd64` image does not run.

TUI container browsing requires Docker CLI; Kubernetes browsing requires kubectl.
Docker Desktop is not required.

## Install on macOS

```sh
curl -fsSL --proto '=https' --tlsv1.2 \
  https://github.com/Palbahngmiyine/Hamn/releases/latest/download/install.sh \
  | /bin/bash
```

It downloads Hamn and its Linux guest image, verifies both, and installs the
`hamn` command in `~/.local/bin`. Update later with `hamn upgrade`.

## Getting started on macOS

```sh
hamn
hamn --headless vm create --profile work --cpu 4 --memory 4 --yes
hamn --headless vm start --profile work --yes
export DOCKER_HOST="unix://$HOME/.hamn/work/docker.sock"
docker compose up -d
```

## Linux and Windows

Build from source with `cargo build --locked -p hamn`. Use the binary in
`target/debug` (`hamn.exe` on Windows). The installer above is for macOS.
For TUI browsing, install the Docker CLI or kubectl for the view you use.

- Linux uses the host kernel. `hamn --headless vm list` returns an empty list.
- Windows lists existing WSL distributions. Use `vm status`, `vm start` or
  `vm stop` with `--profile <distribution>`. Start and stop require WSL 2
  and `--yes`. Each start leaves a `sleep` process in the distribution.
  Stop terminates all its processes, including unrelated workloads.

`hamn --headless docker containers list` uses `DOCKER_HOST`, falling back
to `unix:///var/run/docker.sock` on Linux or `npipe:////./pipe/docker_engine`
on Windows. Selecting a WSL distribution does not select a Docker Engine.
For changes, pass `--host-engine` and `--yes`. To use a Docker CLI context
for reads or changes, select `--context <name>` instead of `--host-engine`.

On every OS, `hamn --headless capabilities` reports the current `platform`
and `supportedOperations`.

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

## Run one image as a service on macOS

A service is a small VM that runs one image and nothing else. It has no
Docker Engine, SSH or shared directory. With `idleSeconds` it goes to sleep
when nobody is connected, and the next connection to its address wakes it.
Describe it in a file and apply it. The image has to be in the Docker Engine
of the profile that `image.profile` names, and that VM has to run.

```yaml
apiVersion: hamn/v1
kind: Service
metadata:
  name: web
spec:
  image:
    profile: work
    reference: nginx:1.27
  port: 80
  listen: 127.0.0.1:20080
  protocol: http
  cpus: 1
  memoryMiB: 256
  rootGiB: 4
  idleSeconds: 600
```

```sh
hamn --headless vm schema
hamn --headless vm apply --profile web --file web.yaml --yes
hamn --headless vm start --profile web --yes
hamn --headless vm status --profile web
hamn --headless vm logs --profile web --tail 50
```

- `vm schema` prints the JSON Schema of the file and an example. It needs no
  profile.
- `vm apply` changes only a stopped service. With another image or `rootGiB` it
  replaces the root disk, and every file written outside the data disk is
  lost. A tag that names a newer image counts as another image. `--dry-run`
  warns when `image` or `rootGiB` changes in the file, but does not look at
  the image.
- `vm list` and `vm status` tell the state (`asleep` means that a connection
  wakes it), why the last start failed, how many connections are open and
  whether the Mac has room for a wake now. `vm status` also tells which
  services are connected. Neither they nor `vm logs` wake a service.
- `vm logs` shows the last lines that the service printed. It does not
  follow. Repeat it with `--watch`.
- `vm delete` keeps the data disk. `vm delete --purge` removes it.
- The value of a name in `secretEnv` comes from the environment of `vm apply`.
  No command shows it, and `vm diagnostics` leaves out what the service
  printed.
- Docker commands, `vm env` and `vm access` do not apply to a service.

In the VM panel (**v**), **s** starts a service, **t** stops it and **l**
shows its logs.

## Development

Use the Rust toolchain in `rust-toolchain.toml` and a native C toolchain.
The macOS build requires Apple Silicon, macOS 13+ and Apple command-line
developer tools.

## Security

Report vulnerabilities as described in [SECURITY.md](SECURITY.md).

## License

Hamn is licensed under the [MIT License](LICENSE).
