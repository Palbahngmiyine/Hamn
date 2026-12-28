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

- Linux uses the host kernel and has no Hamn VM. An image can run there as a
  [service](#run-one-image-as-a-service-on-linux) in a container, and
  `hamn --headless vm list` lists the services.
- Windows lists existing WSL distributions. Use `vm status`, `vm start` or
  `vm stop` with `--profile <distribution>`. Start and stop require WSL 2
  and `--yes`. Each start leaves a `sleep` process in the distribution.
  Stop terminates all its processes, including unrelated workloads.
  A name that a registered service has, whatever the case of its letters, means the
  service in these commands. `vm list` shows a distribution with the same name
  with `targetable: false`; use `wsl.exe` for it.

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
Describe it in a file and apply it.

```yaml
apiVersion: hamn/v1
kind: Service
metadata:
  name: web
spec:
  image:
    profile: work   # the Docker VM that builds the image; it has to run
    build:
      context: .    # the folder of this file, with a Dockerfile
  port: 8080
  listen: 127.0.0.1:20080
  protocol: http
  cpus: 1
  memoryMiB: 256
  rootGiB: 4
  idleSeconds: 600
```

An image that is already in that Docker VM needs no build: write
`reference: nginx:1.27` in place of `build`.

```sh
hamn --headless vm schema
hamn --headless vm apply --profile web --file web.yaml --dry-run
hamn --headless vm apply --profile web --file web.yaml --start --yes
```

1. `vm schema` prints the JSON Schema of the file and an example with its
   Dockerfile. It needs no profile.
2. `vm apply --dry-run` changes nothing. It lists the changes, runs Docker's
   check of the Dockerfile (`buildCheck`) if the Docker VM runs, and warns
   when the root disk would be replaced or a running version stopped. `action`
   is `unknown` when the definition is unchanged but the image has to be built:
   only the build tells whether the service is replaced.
3. `vm apply --start` builds the image, starts the service with it and waits
   until its port answers.
4. If that fails, `error.details` says why: `stage` is the step that failed,
   `output` holds the last lines of the build or of the service,
   `waitedForPort` and `listening` tell a wrong port, and `exitCode`,
   `exitSignal` and `oom` tell how the service ended. Correct the source or
   the file and repeat step 3.

What to know:

- During a build the running version keeps answering. `--start` stops it once
  the new image is converted and the data disk is ready, and its open
  connections end then. The new root disk is made after that. If this fails or
  the new version does not answer, the previous settings and root disk come
  back (`rolledBack` is `true`); that can take up to 220 seconds, in which the
  service does not answer. It can take longer if services that it connects to
  have to start too. The data disk is not rolled back: what the new version
  wrote there stays. `rolledBack` is `null` when nothing had been replaced, and
  `false` when the way back failed; look at `vm status` then.
- `--timeout` (600 seconds by default) covers the build and the start. Going
  back to the previous version can take longer.
- Without `--start`, `vm apply` changes only a stopped service, and `vm start`
  starts it.
- With another image or `rootGiB` the root disk is replaced, and every file
  written outside the data disk is lost. A tag that names a newer image counts
  as another image.
- A build uses the `docker` command of this Mac with buildx, and your registry
  logins, but always the Docker VM of `image.profile`. The build context has to
  be inside the folder of the definition file and cannot be your home folder.
  The Dockerfile cannot be directly in your home folder either.
- Read a definition and its Dockerfile from elsewhere before you apply them.
  The Dockerfile gets the value of every name in `build.secrets`, and what it
  runs can send them away.
- Do not put a secret in `build.args`: the image can keep the value, other users
  of this Mac can see it in the process list during the build, and the output of
  the build, which `vm apply` prints and returns after a failure, shows it. List
  the names of environment variables in `build.secrets` and read them with
  `RUN --mount=type=secret`.
- The values of `build.secrets` and `secretEnv` come from the environment of
  `vm apply`. Those of `secretEnv` are stored: `vm start` does not need them
  again, and a later `vm apply` keeps the stored value of a name that is not
  set. No result shows them, not even in `output`; of a value with
  several lines, only a line of nothing but brackets and commas can stay
  visible. The values of `secretEnv` that the service itself prints are not
  written to its log either, and `vm logs` hides those that are set now, since
  an earlier version of Hamn wrote them; when the definition cannot be read
  it shows nothing and names the folder of the log. A value that you have
  replaced is not known any more: if the service kept it in its data and prints
  it later, the log and `vm logs` show it. `vm diagnostics` leaves out what a
  service printed.
- `vm list` and `vm status` tell the state (`asleep` means that a connection
  wakes it), why the last start failed, how many connections are open and
  whether the Mac has room for a wake now. `vm status` also tells which
  services are connected. Neither they nor `vm logs` wake a service.
- `vm logs` shows the last lines that the service printed. It does not
  follow. Repeat it with `--watch`.
- `vm delete` keeps the data disk. `vm delete --purge` removes it. The build
  cache stays in the Docker VM after both.
- Docker commands, `vm env` and `vm access` do not apply to a service.

In the VM panel (**v**), **s** starts a service, **t** stops it and **l**
shows its logs.

## Run one image as a service on Linux

The definition file and the commands are those of
[macOS](#run-one-image-as-a-service-on-macos). A service is a container of the
Docker Engine that this computer already has, and not a VM. You need Docker 25
or later and the right to use it; Hamn itself needs no root.

The executable has to hold the connection helper, a small Linux program that
Hamn runs in containers of its own. A plain `cargo build` leaves it out, and
`vm apply` then fails with `helperUnavailable`. To put it in, build the helper
with `make -C guest helper` on an `amd64` and on an `arm64` Linux computer with a
static C library, join both with
`make helper-kit AMD64=<file> ARM64=<file> OUT=<folder>`, and set
`HAMN_HELPER_KIT_DIR` to the absolute path of that folder for `cargo build`.

```sh
hamn --headless vm schema
hamn --headless vm apply --profile web --file web.yaml --dry-run
hamn --headless vm apply --profile web --file web.yaml --start --yes
hamn --headless vm status --profile web
```

What is different from macOS:

- Every `image.profile` means the same engine: that of `DOCKER_HOST`, or
  `/var/run/docker.sock`. An engine on another computer (`tcp://`, `ssh://`) is
  refused. The service stays with the engine that it was registered on. To
  move it, use `vm delete` and `vm apply`; its data volume is not moved.
- Hamn downloads no image. The engine must already have the one that `reference`
  names; `docker pull` gets it. Only a `build` can download what its Dockerfile
  names. A `build` needs the Docker CLI with the buildx plugin on this computer,
  and makes an image for the architecture of the engine.
- `vm apply` does not start an engine that is off, also not one that systemd
  would start for the first connection. It fails then, and so does `--dry-run`.
- A service shares the kernel with every other container; on macOS it has one
  of its own. It gets the default rights of a Docker container without
  `CAP_NET_RAW`, a network of its own and no published port. Hamn checks that
  other containers cannot connect to it, when it registers the service and
  after a change of the engine, its default network or a reboot; this takes
  about 5 seconds. If the check fails, the service is not registered or does not
  start. Programs on
  this computer can reach the container by its IP address, also without
  `listen`. If the containers of a rootless engine reach `127.0.0.1` of this
  computer, a service also reaches the `listen` address of another one that is
  not in its `connects`; `vm apply` warns of that.
- The files outside the data volume are in the container. They are lost when the
  image, `rootGiB`, `env`, `secretEnv`, `command`, `args`, `connects` or the
  place of `data` changes, and with `vm reset`, `vm delete`,
  `docker container prune` and `docker system prune`.
- The values of `env` and `secretEnv` can be read with `docker inspect` by
  everyone who can use the engine. The values of `secretEnv` that the
  service itself prints are not written to its log, and `vm logs` hides those
  that are set now. A value that you have replaced is not known any more: if
  the service kept it in its data and prints it later, the log and
  `vm logs` show it.
- `rootGiB` and `data.sizeGiB` are not applied: Docker sets no limit there.
  `cpus` cannot be more than the engine has. `vm status` lists what does not
  apply in `notApplied`. `left` names containers that still run although the
  service is off, or says that the engine did not tell.
- A service does not start while `memoryMiB` is not free there. The connection
  helper of a running service uses some memory beside it, which is not counted.
- `vm delete` keeps the data volume, and `vm delete --purge` removes it. If the
  volume is missing, for example after `docker volume prune --all`, the service
  does not start with an empty one but fails.
- `vm stop`, `vm reset` and `vm delete` need the engine and remove nothing when
  it does not answer. If the engine is gone for good, `vm delete --forget`
  closes the address and deletes the settings and records of the service without
  asking an engine. The answer names the container, network, volumes and image
  tag that may still be there. A later `vm delete --purge` removes nothing of
  them; it fails and names the commands that do, as long as the engine that
  `DOCKER_HOST` names now still has them. It looks into no other engine.

The address of a sleeping service stays open in one of two ways. `openedBy` of
`vm status` tells which:

- `systemd`: a socket of your systemd user manager. No Hamn process runs while
  the service sleeps. The user manager ends some seconds after your last logout,
  and the addresses with it. To keep them open, run `loginctl enable-linger`,
  which can need administrator rights; Hamn does not change this setting.
- `resident`: without a systemd user manager, one process, `hamn service-host`,
  opens the addresses of all services. When it ends, no service wakes until the
  next `vm start`. `atLogin: true` is refused there.

The state `closed` means that the address was lost. `reason` tells why, and
`vm start` opens it again.

In the Containers workspace, **v** lists the services. **s** starts the selected
one, **t** stops it, **l** shows its logs and **Enter** its details.

## Development

Use the Rust toolchain in `rust-toolchain.toml` and a native C toolchain.
The macOS build requires Apple Silicon, macOS 13+ and Apple command-line
developer tools.

## Security

Report vulnerabilities as described in [SECURITY.md](SECURITY.md).

## License

Hamn is licensed under the [MIT License](LICENSE).
