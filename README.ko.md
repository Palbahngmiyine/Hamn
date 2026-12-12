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

- Linux에서는 호스트 커널을 사용합니다. `hamn --headless vm list`는 빈 목록을 반환합니다.
- Windows에서는 설치된 WSL 배포판을 나열합니다. `vm status`, `vm start`,
  `vm stop`에 `--profile <배포판 이름>`을 지정합니다. 시작과 중지에는 WSL 2와
  `--yes`가 필요합니다. 시작할 때마다 배포판에 `sleep` 프로세스가 하나씩 남습니다.
  중지하면 다른 작업을 포함해 해당 배포판의 모든 프로세스가 종료됩니다.

`hamn --headless docker containers list`는 `DOCKER_HOST`에 연결합니다. 기본값은
Linux에서 `unix:///var/run/docker.sock`, Windows에서 `npipe:////./pipe/docker_engine`입니다.
WSL 배포판 선택은 Docker Engine에 영향을 주지 않습니다. 변경 작업에는
`--host-engine`과 `--yes`를 지정합니다. Docker CLI 컨텍스트로 조회하거나 변경하려면
`--host-engine` 대신 `--context <이름>`을 지정합니다.

모든 운영체제에서 `hamn --headless capabilities`로 현재 `platform`과 지원 작업
목록인 `supportedOperations`를 확인할 수 있습니다.

## 개발

`rust-toolchain.toml`의 Rust 툴체인과 호스트용 C 도구가 필요합니다.
macOS 빌드에는 macOS 13 이상의 Apple Silicon Mac과 Apple 명령줄 개발자 도구가 필요합니다.

## 보안

취약점은 [SECURITY.md](SECURITY.md)에 적힌 방법으로 제보해 주세요.

## 라이선스

Hamn은 [MIT 라이선스](LICENSE)로 배포됩니다.
