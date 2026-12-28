# Hamn

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/branding/hamn-icon.svg">
  <img src="assets/branding/hamn-icon-on-light.svg" alt="Hamn" width="100">
</picture>

[English](README.md)

----

Hamn은 macOS에서 Linux VM과 VM의 Docker Engine을 관리합니다. Linux와
Windows에서는 설치된 Docker Engine에 연결합니다. 세 운영체제 모두 외부 Kubernetes
클러스터에 연결할 수 있습니다. `hamn`은 터미널 화면을 열고, `hamn --headless`는
자동화를 위한 JSON·NDJSON을 출력합니다.

----

## macOS 요구 사항

- macOS 13 이상의 Apple Silicon Mac.
- 컨테이너 이미지는 `linux/arm64`용이어야 합니다. 게스트 이미지에는 amd64 에뮬레이션
  (Rosetta, qemu)이 없으므로 `linux/amd64` 이미지는 실행되지 않습니다.

TUI 컨테이너 탐색에는 Docker CLI, Kubernetes 탐색에는 kubectl이 필요합니다.
Docker Desktop은 필요하지 않습니다.

## macOS 설치

```sh
curl -fsSL --proto '=https' --tlsv1.2 \
  https://github.com/Palbahngmiyine/Hamn/releases/latest/download/install.sh \
  | /bin/bash
```

설치기는 Hamn과 Linux 게스트 이미지를 내려받아 둘 다 검증한 뒤 `hamn` 명령을
`~/.local/bin`에 설치합니다. 이후 업데이트는 `hamn upgrade`로 합니다.

## macOS에서 시작하기

```sh
hamn
hamn --headless vm create --profile work --cpu 4 --memory 4 --yes
hamn --headless vm start --profile work --yes
export DOCKER_HOST="unix://$HOME/.hamn/work/docker.sock"
docker compose up -d
```

## Linux와 Windows

`cargo build --locked -p hamn`으로 소스에서 빌드한 뒤 `target/debug`의
`hamn`(Windows에서는 `hamn.exe`)을 실행합니다. 위 설치기는 macOS 전용입니다.
TUI에서 사용할 화면에 따라 Docker CLI나 kubectl을 설치합니다.

- Linux에서는 호스트 커널을 사용하며 Hamn VM이 없습니다. 이미지를 컨테이너
  [서비스](#linux에서-이미지-하나를-서비스로-실행하기)로 실행할 수 있고,
  `hamn --headless vm list`는 서비스를 나열합니다.
- Windows에서는 설치된 WSL 배포판을 나열합니다. `vm status`, `vm start`,
  `vm stop`에 `--profile <배포판 이름>`을 지정합니다. 시작과 중지에는 WSL 2와
  `--yes`가 필요합니다. 시작할 때마다 배포판에 `sleep` 프로세스가 하나씩 남습니다.
  중지하면 다른 작업을 포함해 해당 배포판의 모든 프로세스가 종료됩니다.
  등록된 서비스와 이름이 같으면(대소문자는 구별하지 않습니다) 이 명령들은 서비스에
  적용됩니다. `vm list`는 그런 배포판을 `targetable: false`로 표시하며, 그 배포판은
  `wsl.exe`로 관리하세요.

`hamn --headless docker containers list`는 `DOCKER_HOST`에 연결합니다. 기본값은
Linux에서 `unix:///var/run/docker.sock`, Windows에서 `npipe:////./pipe/docker_engine`입니다.
WSL 배포판 선택은 Docker Engine에 영향을 주지 않습니다. 변경 작업에는
`--host-engine`과 `--yes`를 지정합니다. Docker CLI 컨텍스트로 조회하거나 변경하려면
`--host-engine` 대신 `--context <이름>`을 지정합니다.

모든 운영체제에서 `hamn --headless capabilities`로 현재 `platform`과 지원 작업
목록인 `supportedOperations`를 확인할 수 있습니다.

## 에이전트 작업 폴더별 VM 자원 확인

macOS용 Hamn에서 첫 번째 명령을 실행하면 에이전트의 현재 작업 폴더와 연결된 프로필을
JSON으로 받습니다. 두 번째는 전체 프로필을, 세 번째는 `work` 프로필만 조회합니다.

```sh
hamn --headless vm access --workspace .
hamn --headless vm access
hamn --headless vm access --profile work
```

Containers 화면에서 **A**를 누르면 작업 폴더별 프로필과 VM 상태, 설정된 CPU·메모리·디스크를
비교할 수 있습니다. **/**로 검색하고 **Enter**로 공유 경로와 쓰기 허용 여부, Docker 자원을
확인합니다. **R**로 새로 고치고 **Esc**로 돌아갑니다. `:vm access --workspace .`처럼 조회 범위를
지정해도 됩니다.

- `--workspace`에는 현재 폴더(`.`)나 절대 경로를 넣습니다. 작업 폴더 아래에서 실행해도
  상위 폴더에 연결된 프로필을 찾습니다. 일치하는 프로필이 없으면 `data`는 빈 배열입니다.
  `match`가 `workspace`이면 `vm up`이 기록한 폴더의 경로와 파일 시스템 식별자가 일치합니다.
  `sharedDirectory`이면 일반 프로필이 해당 경로를 공유하도록 설정되어 있습니다.
  같은 위치에 새로 만든 폴더 등 확인할 수 없는 연결은 전체 목록에서 `unverified`로 표시합니다.
- `sharedDirectories`와 VM 용량은 저장된 설정입니다. 실행 중인 VM의 실제 마운트나 남은 용량은
  다를 수 있습니다. `resources`에는 Docker에서 조회한 컨테이너·이미지·볼륨·네트워크가 들어갑니다.
  조회하지 않은 경우 `null`, 빈 목록은 `[]`이며 실패 원인은 `resources.errors`에 표시합니다.

조회는 VM을 시작하거나 정리하지 않습니다. Hamn은 명령을 실행한 사용자의 환경에서 조회하며
에이전트별 신원이나 쓰기 권한을 확인하지 않습니다. 같은 폴더를 쓰는 에이전트는 구별되지 않습니다.

## macOS에서 이미지 하나를 서비스로 실행하기

서비스는 이미지 하나만 실행하는 작은 VM입니다. Docker Engine, SSH, 공유
디렉터리가 없습니다. `idleSeconds`를 적으면 연결이 없을 때 잠들고, 그 주소로
다음 연결이 오면 깨어납니다. 파일에 정의를 적고 적용합니다.

```yaml
apiVersion: hamn/v1
kind: Service
metadata:
  name: web
spec:
  image:
    profile: work   # 이미지를 빌드할 Docker VM. 실행 중이어야 합니다
    build:
      context: .    # Dockerfile이 있는, 이 파일의 폴더
  port: 8080
  listen: 127.0.0.1:20080
  protocol: http
  cpus: 1
  memoryMiB: 256
  rootGiB: 4
  idleSeconds: 600
```

그 Docker VM에 이미 있는 이미지는 빌드하지 않아도 됩니다. `build` 대신
`reference: nginx:1.27`처럼 적습니다.

```sh
hamn --headless vm schema
hamn --headless vm apply --profile web --file web.yaml --dry-run
hamn --headless vm apply --profile web --file web.yaml --start --yes
```

1. `vm schema`는 정의 파일의 JSON Schema와, Dockerfile을 포함한 예시를 출력합니다.
   프로필이 없어도 됩니다.
2. `vm apply --dry-run`은 아무것도 바꾸지 않습니다. 바뀔 항목을 보여 주고, Docker VM이
   실행 중이면 Docker의 Dockerfile 검사 결과(`buildCheck`)도 보여 줍니다. 루트
   디스크가 교체되거나 실행 중인 버전이 멈출 때는 경고합니다. 정의는 그대로지만 이미지를
   빌드해야 하면 `action`이 `unknown`입니다. 서비스가 교체될지는 빌드해야 알 수 있습니다.
3. `vm apply --start`는 이미지를 빌드해 서비스를 시작하고, 포트가 응답할 때까지
   기다립니다.
4. 실패하면 `error.details`에 이유가 있습니다. `stage`는 실패한 단계, `output`은 빌드나
   서비스가 마지막으로 출력한 줄들입니다. `waitedForPort`와 `listening`으로 포트가
   잘못됐는지, `exitCode`, `exitSignal`, `oom`으로 서비스가 어떻게 끝났는지 알 수
   있습니다. 소스나 정의 파일을 고치고 3번을 반복하세요.

알아 둘 점:

- 빌드하는 동안 실행 중인 버전은 계속 응답합니다. `--start`는 새 이미지의 변환과 데이터
  디스크 준비가 끝나면 실행 중인 버전을 멈추며, 그때 열려 있던 연결은 끊깁니다. 새 루트
  디스크는 그다음에 만듭니다. 이 단계가 실패하거나 새 버전이 응답하지 않으면 이전 설정과
  루트 디스크로 돌아갑니다(`rolledBack`이 `true`). 돌아가기까지 최대 220초가 걸릴 수 있고,
  그동안 서비스는 응답하지 않습니다. 이 서비스가 연결하는 다른 서비스도 시작해야 하면 더
  걸릴 수 있습니다. 데이터 디스크는 되돌리지 않으므로 새 버전이 쓴 내용이 남습니다.
  교체하기 전에 실패했으면 `rolledBack`이 `null`이고, 되돌리지 못했으면 `false`입니다.
  `false`이면 `vm status`를 확인하세요.
- `--timeout`(기본 600초)은 빌드와 시작을 합한 시간입니다. 이전 버전으로 돌아가는 데는
  더 걸릴 수 있습니다.
- `--start`가 없으면 `vm apply`는 멈춘 서비스만 바꾸고, 시작은 `vm start`로 합니다.
- 이미지나 `rootGiB`가 달라지면 루트 디스크를 새로 만들므로, 데이터 디스크 밖에 쓴
  파일은 모두 사라집니다. 같은 태그가 새 이미지를 가리켜도 다른 이미지입니다.
- 빌드에는 이 Mac의 `docker` 명령과 buildx, 저장된 레지스트리 로그인을 쓰지만 대상은 항상
  `image.profile`의 Docker VM입니다. 빌드 컨텍스트는 정의 파일이 있는 폴더 안에 있어야
  합니다. 컨텍스트로 홈 폴더를 쓸 수 없고, Dockerfile을 홈 폴더 바로 아래에 둘 수도 없습니다.
- 다른 곳에서 받은 정의 파일과 Dockerfile은 적용하기 전에 읽어 보세요. Dockerfile은
  `build.secrets`에 적힌 모든 이름의 값을 받으며, 거기서 실행하는 명령이 그 값을 밖으로
  보낼 수 있습니다.
- `build.args`에는 비밀값을 넣지 마세요. 이미지에 값이 남을 수 있고, 빌드하는 동안 이
  Mac의 다른 사용자가 프로세스 목록에서 볼 수 있으며, `vm apply`가 출력하고 실패했을 때
  돌려주는 빌드 출력에도 값이 나옵니다. 비밀값은 환경변수 이름을 `build.secrets`에
  적고 `RUN --mount=type=secret`으로 읽습니다.
- `build.secrets`와 `secretEnv`의 값은 `vm apply`의 환경변수에서 가져옵니다. `secretEnv`의
  값은 저장되므로 `vm start`에는 환경변수가 필요 없고, 나중에 `vm apply`를 실행할 때
  환경변수가 없는 이름은 저장된 값을 그대로 씁니다. `output`을 포함해 어떤 결과에도 이
  값들이 나오지 않습니다. 다만 값이 여러 줄이면 괄호와 쉼표로만 된 줄은 보일 수 있습니다. 서비스가 직접 출력한 `secretEnv`의 값은 로그에도 적지 않습니다.
  이전 버전의 Hamn은 적었으므로 `vm logs`가 지금 설정된 값을 가리며, 정의를 읽을 수
  없으면 아무것도 보여 주지 않고 로그 폴더를 알려 줍니다. 다른 값으로 바꾼 뒤에는 이전 값을
  알 수 없습니다. 서비스가 이전 값을 데이터에 저장해 두었다가 나중에 출력하면 로그와
  `vm logs`에 그대로 나옵니다. `vm diagnostics`는 서비스가 출력한 내용을 넣지 않습니다.
- `vm list`와 `vm status`는 상태(`asleep`은 연결이 오면 깨어난다는 뜻), 마지막
  시작이 실패한 이유, 열린 연결 수, 지금 깨울 여유가 있는지를 알려 줍니다. 어느
  서비스가 연결했는지는 `vm status`가 알려 줍니다. 두 명령과 `vm logs`는 서비스를
  깨우지 않습니다.
- `vm logs`는 서비스가 출력한 마지막 줄들을 보여 줍니다. 이어서 보여 주지는
  않으므로 `--watch`로 반복하세요.
- `vm delete`는 데이터 디스크를 남깁니다. `vm delete --purge`는 지웁니다. 두 경우 모두
  Docker VM의 빌드 캐시는 남습니다.
- Docker 명령, `vm env`, `vm access`는 서비스에 쓸 수 없습니다.

VM 패널(**v**)에서 **s**는 서비스를 시작하고, **t**는 멈추고, **l**은 로그를
보여 줍니다.

## Linux에서 이미지 하나를 서비스로 실행하기

정의 파일과 명령은 [macOS](#macos에서-이미지-하나를-서비스로-실행하기)와 같습니다.
서비스는 VM이 아니라 이 컴퓨터에 이미 있는 Docker Engine의 컨테이너입니다.
Docker 25 이상과 그 엔진을 쓸 권한이 필요합니다. Hamn 자체에는 root 권한이
필요하지 않습니다.

실행 파일에는 연결 도우미가 들어 있어야 합니다. Hamn이 별도의 컨테이너에서 실행하는
작은 Linux 프로그램입니다. `cargo build`만 실행하면 들어가지 않으며, 그때 `vm apply`는
`helperUnavailable`로 실패합니다. 넣으려면 정적 C 라이브러리가 있는 `amd64`와 `arm64`
Linux 컴퓨터에서 각각 `make -C guest helper`로 도우미를 빌드하고,
`make helper-kit AMD64=<파일> ARM64=<파일> OUT=<폴더>`로 묶은 다음, 그 폴더의 절대 경로를
`HAMN_HELPER_KIT_DIR`에 넣고 `cargo build`를 실행하세요.

```sh
hamn --headless vm schema
hamn --headless vm apply --profile web --file web.yaml --dry-run
hamn --headless vm apply --profile web --file web.yaml --start --yes
hamn --headless vm status --profile web
```

macOS와 다른 점:

- `image.profile`에 어떤 이름을 적어도 같은 엔진을 씁니다. `DOCKER_HOST`의 엔진이며,
  없으면 `/var/run/docker.sock`입니다. 다른 컴퓨터의 엔진(`tcp://`, `ssh://`)은
  거부합니다. 서비스는 등록할 때의 엔진을 계속 씁니다. 엔진을 바꾸려면 `vm delete` 뒤에
  `vm apply`를 실행하세요. 데이터 볼륨은 옮겨지지 않습니다.
- Hamn은 이미지를 내려받지 않습니다. `reference`의 이미지는 엔진에 이미 있어야 하며,
  `docker pull`로 받을 수 있습니다. `build`에서만 Dockerfile에 적은 이미지를 내려받을 수
  있습니다. `build`에는 이 컴퓨터의 Docker CLI와 buildx 플러그인이 필요하며, 이미지는
  엔진의 아키텍처로 만듭니다.
- `vm apply`는 꺼진 엔진을 켜지 않습니다. 첫 연결 때 systemd가 켜 주는 엔진도
  마찬가지입니다. 이때는 `--dry-run`도 실패합니다.
- 서비스는 다른 컨테이너와 커널을 공유합니다. macOS에서는 서비스마다 커널이
  따로 있습니다. 컨테이너는 Docker의 기본 권한에서 `CAP_NET_RAW`를 뺀 권한과 전용
  네트워크를 받고, 공개하는 포트는 없습니다. Hamn은 다른 컨테이너가 서비스에 연결할 수
  없는지 확인합니다. 서비스를 등록할 때와, 엔진이나 엔진의 기본 네트워크가 바뀌거나
  재부팅한 뒤에 확인하며, 약 5초가 걸립니다. 확인에 실패하면 서비스를 등록하지 않거나
  시작하지 않습니다. 이 컴퓨터의 프로그램은 `listen`이 없어도 컨테이너의 IP 주소로 연결할 수
  있습니다. rootless 엔진의 컨테이너가 이 컴퓨터의 `127.0.0.1`에 연결할 수 있으면, 서비스는
  `connects`에 없는 다른 서비스의 `listen` 주소에도 연결할 수 있습니다. 이때는
  `vm apply`가 경고합니다.
- 데이터 볼륨 밖의 파일은 컨테이너에 있습니다. 이미지, `rootGiB`, `env`, `secretEnv`,
  `command`, `args`, `connects`, `data`의 위치가 바뀌면 사라집니다. `vm reset`,
  `vm delete`, `docker container prune`, `docker system prune`을 실행해도 사라집니다.
- `env`와 `secretEnv`의 값은 엔진을 쓸 수 있는 사람이면 누구나 `docker inspect`로 볼 수
  있습니다. 서비스가 직접 출력한 `secretEnv`의 값은 로그에 적지 않으며, `vm logs`는
  지금 설정된 값을 가립니다. 다른 값으로 바꾼 뒤에는 이전 값을 알 수 없습니다. 서비스가 이전
  값을 데이터에 저장해 두었다가 나중에 출력하면 로그와 `vm logs`에
  그대로 나옵니다.
- `rootGiB`와 `data.sizeGiB`는 적용되지 않습니다. Docker가 그 크기를 제한하지 않습니다.
  `cpus`는 엔진의 CPU 수를 넘을 수 없습니다. 적용되지 않는 설정은 `vm status`의
  `notApplied`에 나옵니다. `left`에는 서비스가 꺼졌는데도 실행 중인 컨테이너의 이름이
  나오며, 엔진이 알려 주지 않으면 확인하지 못했다고 나옵니다.
- `memoryMiB`만큼의 메모리가 비어 있지 않으면 서비스를 시작하지 않습니다. 켜진 서비스의
  연결 도우미도 메모리를 조금 쓰지만, 이 판정에는 넣지 않습니다.
- `vm delete`는 데이터 볼륨을 남기고, `vm delete --purge`는 지웁니다.
  `docker volume prune --all` 등으로 볼륨이 없어지면 빈 볼륨으로 시작하지 않고
  실패합니다.
- `vm stop`, `vm reset`, `vm delete`는 엔진이 있어야 하며, 엔진이 답하지 않으면 아무것도
  지우지 않습니다. 엔진이 완전히 없어졌으면 `vm delete --forget`이 엔진에 묻지 않고 주소를
  닫고 서비스의 설정과 기록을 지웁니다. 남아 있을 수 있는 컨테이너, 네트워크, 볼륨, 이미지 태그의
  이름은 결과에 나옵니다. 그 뒤의 `vm delete --purge`는 이것들을 지우지 않습니다. 지금
  `DOCKER_HOST`가 가리키는 엔진에 남아 있는 동안에는 실패하며, 지우는 명령을 알려 줍니다.
  다른 엔진은 확인하지 않습니다.

잠든 서비스의 주소를 열어 두는 방법은 두 가지이며, `vm status`의 `openedBy`로 알 수
있습니다.

- `systemd`: systemd 사용자 관리자의 소켓이 엽니다. 서비스가 잠든 동안 실행 중인 Hamn
  프로세스가 없습니다. 마지막으로 로그아웃하고 몇 초 뒤에 사용자 관리자가 끝나며, 주소도
  함께 닫힙니다. 계속 열어 두려면 `loginctl enable-linger`를 실행하세요. 관리자 권한이
  필요할 수 있으며, Hamn은 이 설정을 바꾸지 않습니다.
- `resident`: systemd 사용자 관리자가 없으면 `hamn service-host` 프로세스 하나가 모든
  서비스의 주소를 엽니다. 이 프로세스가 끝나면 다음 `vm start`까지 어떤 서비스도 깨어나지
  않습니다. 이 경우 `atLogin: true`는 거부합니다.

상태 `closed`는 주소가 닫혔다는 뜻입니다. `reason`이 이유를 알려 주고, `vm start`로
다시 엽니다.

Containers 화면에서 **v**를 누르면 서비스 목록이 나옵니다. **s**는 선택한 서비스를
시작하고, **t**는 멈추고, **l**은 로그를, **Enter**는 자세한 상태를 보여 줍니다.

## 개발

`rust-toolchain.toml`의 Rust 툴체인과 호스트용 C 도구가 필요합니다.
macOS 빌드에는 macOS 13 이상의 Apple Silicon Mac과 Apple 명령줄 개발자 도구가 필요합니다.

## 보안

취약점은 [SECURITY.md](SECURITY.md)에 적힌 방법으로 제보해 주세요.

## 라이선스

Hamn은 [MIT 라이선스](LICENSE)로 배포됩니다.
