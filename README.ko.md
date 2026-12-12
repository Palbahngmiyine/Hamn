# Hamn

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/branding/hamn-icon.svg">
  <img src="assets/branding/hamn-icon-on-light.svg" alt="Hamn" width="100">
</picture>

[English](README.md)

----

Hamn은 하나의 macOS 실행 파일로 Linux VM, VM의 Docker Engine, 외부 Kubernetes
클러스터를 관리합니다. `hamn`은 터미널 화면을 열고, `hamn --headless`는
자동화를 위한 JSON·NDJSON을 출력합니다.

----

## 요구 사항

- macOS 13 이상의 Apple Silicon Mac.
- 컨테이너 이미지는 `linux/arm64`용이어야 합니다. 게스트 이미지에는 amd64 에뮬레이션
  (Rosetta, qemu)이 없으므로 `linux/amd64` 이미지는 실행되지 않습니다.

TUI 컨테이너 탐색에는 Docker CLI, Kubernetes 탐색에는 kubectl이 필요합니다.
Docker Desktop은 필요하지 않습니다.

## 설치

```sh
curl -fsSL --proto '=https' --tlsv1.2 \
  https://github.com/Palbahngmiyine/Hamn/releases/latest/download/install.sh \
  | /bin/bash
```

설치기는 Hamn과 Linux 게스트 이미지를 내려받아 둘 다 검증한 뒤 `hamn` 명령을
`~/.local/bin`에 설치합니다. 이후 업데이트는 `hamn upgrade`로 합니다.

## 시작하기

```sh
hamn
hamn --headless vm create --profile work --cpu 4 --memory 4 --yes
hamn --headless vm start --profile work --yes
export DOCKER_HOST="unix://$HOME/.hamn/work/docker.sock"
docker compose up -d
```

`hamn --headless capabilities`는 모든 헤드리스 작업을 보여 줍니다.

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

## 개발

소스에서 빌드하려면 macOS 13 이상의 Apple Silicon Mac, Apple 명령줄 개발자 도구,
`rust-toolchain.toml`의 Rust 툴체인이 필요합니다.

## 보안

취약점은 [SECURITY.md](SECURITY.md)에 적힌 방법으로 제보해 주세요.

## 라이선스

Hamn은 [MIT 라이선스](LICENSE)로 배포됩니다.
