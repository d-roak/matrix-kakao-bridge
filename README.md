# matrix-kakao-bridge

[English](README.en.md)

카카오톡과 Matrix를 잇는 개인용 브리지입니다. redroid 컨테이너에서 공식 카카오톡 앱을 보조 기기(태블릿)로 로그인해 두고, Rust로 작성한 브리지가 앱의 SQLite DB를 읽어 Matrix 방으로 옮깁니다. Matrix에서 쓴 글과 이미지는 `adb`를 통해 앱이 보냅니다.

> **실제 카카오톡에서는 한 번도 실행해 보지 않았습니다.** 로그인, DB 읽기, 복호화(공개된 테스트 벡터 제외), 전송이 모두 실기기 미검증 상태입니다. [검증 상태](#검증-상태)를 먼저 읽으세요.

## 계정 정지 위험과 카카오 정책

- 카카오는 개인 계정용 공개 메시징 API를 제공하지 않습니다. 이 브리지는 비공식 방법이며, 카카오 이용약관과 운영정책 위반으로 판단되어 **계정이 제한되거나 영구 정지될 수 있습니다.** 약관은 직접 확인하세요.
- 앱을 수정하지 않고 공식 앱을 쓴다고 해서 안전하다는 근거는 없습니다. 에뮬레이션 환경 자체가 탐지될 수도 있습니다.
- 잃으면 곤란한 계정에는 쓰지 마세요.

브리지가 지키는 제한은 다음과 같습니다. 위험을 줄이려는 장치일 뿐 없애지는 못합니다.

- 소유자 MXID 한 명이 브리지된 방에 직접 쓴 내용만 보냅니다. 다른 사람의 이벤트는 무시합니다.
- 결과를 알 수 없는 전송은 다시 시도하지 않고 방에 알립니다. 전송 중에 브리지가 재시작돼도 같습니다.
- 전송은 `chat_logs`에 행이 생긴 것을 확인해야 성공으로 처리합니다.
- 전송 간격은 기본 3초(최소 2초)이고, 대기열은 20건까지입니다. 5분 넘게 대기한 메시지는 버립니다.
- 백필은 로컬 DB만 읽습니다. 기본값은 채팅방당 50개입니다.

## 구조

```
redroid (공식 카카오톡) ── /data 볼륨 ──> bridge ──> Tuwunel (appservice API)
        ^                                  |
        └────────── adb (내부 네트워크) ────┘
```

| 경로 | 내용 |
|---|---|
| `src/kakao.rs`, `src/crypto.rs` | 카카오톡 DB와 설정 파일 읽기(읽기 전용), 복호화 |
| `src/engine.rs` | 수집, 전송, 수정·삭제 반영. 작업 하나가 순서대로 처리 |
| `src/appservice.rs`, `src/matrix.rs` | homeserver와 주고받는 부분 |
| `src/device.rs` | `adb` 호출 |
| `src/state.rs` | 브리지 자체 SQLite (중복 방지, 커서, 전송 대기열) |
| `helper/SendHelper.java` | Android에서 `app_process`로 실행하는 전송 도우미 |

Java 파일이 하나 있는 이유: 카카오톡 답장 서비스는 본문을 `RemoteInput`(ClipData)으로 받는데 `am` 명령으로는 만들 수 없습니다. Docker 빌드 단계에서 컴파일합니다. 이때 Google에서 Android 34 플랫폼을 내려받으므로 Android SDK 라이선스에 동의하는 것이 됩니다.

## 준비물

- 전용 Ubuntu 24.04 VM. redroid 컨테이너는 `privileged`로 실행되므로 다른 서비스와 섞지 마세요. 카카오톡 네이티브 라이브러리 때문에 arm64 호스트를 권합니다(x86_64는 미검증).
- Docker와 Compose 플러그인
- Tuwunel homeserver (v2.1.0으로 확인, 연합 꺼짐)와 소유자 계정
- 작업용 컴퓨터의 `adb`, [scrcpy](https://github.com/Genymobile/scrcpy)
- 카카오톡이 설치된 본인 휴대폰

## 설치

### 1. 호스트

```sh
sudo ./scripts/setup-host.sh
```

`binder_linux` 모듈을 설치하고 부팅 때 올라오게 설정합니다.

### 2. appservice 등록

```sh
cp appservice/kakao.example.yaml appservice/kakao.yaml
cp appservice/doublepuppet.example.yaml appservice/doublepuppet.yaml
openssl rand -hex 32   # 토큰마다 새로 생성
```

- `CHANGE_ME_*`를 모두 채웁니다. 서버 이름이 `droak.sh`가 아니면 정규식도 바꿉니다.
- `kakao.yaml`의 `url`은 homeserver가 브리지에 접속하는 주소입니다. homeserver가 같은 호스트에서 직접 실행 중이면 `http://127.0.0.1:29318` 그대로 둡니다.
- 두 파일을 Tuwunel의 appservice 디렉터리(`appservice_dir` 또는 `TUWUNEL_APPSERVICE_DIR`)에 넣고 재시작합니다.

homeserver가 컨테이너라면 `docker-compose.override.yml`로 네트워크를 연결하고, `url`은 `http://bridge:29318`, `KMB_HOMESERVER_URL`은 `http://<homeserver 서비스 이름>:8008`로 둡니다.

```yaml
services:
  bridge:
    networks: [kakao, matrix]
networks:
  matrix:
    external: true
    name: <homeserver의 네트워크 이름>
```

브리지 컨테이너에서 호스트의 homeserver에 접속할 때는 `http://host.docker.internal:8008`을 쓸 수 있습니다. 단, homeserver가 `127.0.0.1`에만 바인딩되어 있으면 닿지 않습니다.

`doublepuppet.yaml`의 `as_token`을 가진 사람은 소유자 이름으로 무엇이든 할 수 있습니다. 비밀번호처럼 관리하세요.

### 3. 환경 파일

```sh
cp .env.example .env
chmod 600 .env
```

`KAKAO_UID`는 아직 비워 둡니다. `OPERATOR_ADBKEY_PUB`에는 작업용 컴퓨터의 `~/.android/adbkey.pub` 내용을 넣습니다(없으면 `adb start-server`를 한 번 실행). `.env.example`에 없는 `KMB_` 설정을 직접 추가하면 브리지가 시작을 거부합니다.

### 4. redroid 실행과 화면 접속

```sh
docker compose -f docker-compose.yml -f docker-compose.login.yml up -d --build redroid
```

작업용 컴퓨터에서:

```sh
ssh -N -L 5555:127.0.0.1:5555 user@server   # 열어 둔 채로
adb connect localhost:5555
scrcpy -s localhost:5555
```

ADB 5555는 로그인용 compose 파일을 함께 쓸 때만, 서버의 `127.0.0.1`에만 열립니다. **절대 외부에 공개하지 마세요.** 승인된 ADB 클라이언트는 root 권한과 계정 전체를 얻습니다. 처음에는 모르는 키로 접속이 거부되는지도 확인하세요(`ro.adb.secure=1`이 이 이미지에서 적용되는지는 미검증).

### 5. 카카오톡 설치

이 저장소는 APK를 포함하거나 내려받지 않습니다. 휴대폰을 USB로 연결해 Play 스토어에서 받은 APK를 옮기는 방법을 권합니다.

```sh
adb -d shell pm path com.kakao.talk        # 나오는 경로를 모두
adb -d pull <경로>                          # 하나씩 받은 뒤
adb -s localhost:5555 install-multiple *.apk
```

- `apksigner verify --print-certs`로 서명이 휴대폰의 것과 같은지 확인합니다.
- 휴대폰의 split APK가 redroid의 CPU 구조와 맞아야 합니다.
- 자동 업데이트가 되지 않게 두고, 올릴 때는 직접 올립니다. 26.10에서 전송 방식이 바뀐 전례가 있습니다.

### 6. 보조 기기로 로그인

> **경고: 로그인 화면에서 반드시 "다른 기기와 함께 사용"을 선택하세요.** 이 선택지가 없거나, 주 기기를 옮기겠느냐고 물으면 **거기서 멈추세요.** 계속 진행하면 휴대폰의 카카오톡이 로그아웃될 수 있습니다.

- 태블릿으로 설정해 두어도 이 선택지가 반드시 나온다는 보장은 없습니다.
- 대화 복원은 거절하는 것을 권합니다.
- 로그인 직후 휴대폰이 여전히 로그인 상태인지 확인합니다.
- 모바일 보조 기기는 계정당 하나로 알려져 있습니다. 쓰던 태블릿이 있다면 로그아웃됩니다.

로그인한 뒤:

- 알림을 켜 두고, 배터리 최적화 대상에서 카카오톡을 제외합니다.
- 앱은 채팅방 밖(홈 화면)에 둡니다.
- 알림이 켜진 방에서 **다른 사람의 메시지를 한 번 받으세요.** 그전에는 `NotificationReferer`가 없어 전송이 실패합니다.

### 7. 브리지 실행

```sh
docker compose exec redroid stat -c %u /data/data/com.kakao.talk
```

출력된 숫자를 `.env`의 `KAKAO_UID`에 넣고, 5555 포트를 닫으면서 전체를 실행합니다.

```sh
docker compose up -d --build
docker compose logs -f bridge
```

채팅방마다 Matrix 방이 만들어지고 소유자만 초대되어 자동으로 참여합니다. 보낸 사람은 `@kakao_<id>` 가상 사용자로, 내가 쓴 글은 더블 퍼펫으로 내 계정에 표시됩니다. **방은 암호화하지 않은 상태로 쓰세요.** 암호화된 메시지는 보내지 않고 안내만 남깁니다.

## 권한

| 컨테이너 | 사용자 | 이유 |
|---|---|---|
| `bridge` | 카카오톡 앱 uid | DB 파일 소유자와 같아야 읽을 수 있음. root 아님, capability 없음, 읽기 전용 루트 파일시스템 |
| `init` | root, 네트워크 없음 | Android의 `adb_keys`를 쓰고 state 볼륨 소유자를 바꾼 뒤 종료 |
| `redroid` | privileged | Android를 컨테이너에서 돌리려면 필요 |

Android 볼륨은 브리지에 읽기/쓰기로 마운트됩니다. SQLite WAL을 읽으려면 `-shm`에 쓸 수 있어야 하기 때문입니다. 브리지는 DB를 읽기 전용으로 열지만, 버그가 있다면 앱 데이터를 손상시킬 수 있는 권한입니다. state 볼륨에는 ADB 키와 아직 확정되지 않은 전송 본문이 들어 있습니다.

## 한계

- **실제 카카오톡에서 실행해 본 적이 없습니다**([검증 상태](#검증-상태) 참고).
- 계정이 정지될 수 있습니다([위 설명](#계정-정지-위험과-카카오-정책) 참고).
- Android 컨테이너가 privileged라서 전용 머신이 필요합니다.
- 소유자 한 명, 카카오톡 계정 하나, 암호화하지 않은 Matrix 방만 지원합니다.
- 독립적인 보안 검토, `cargo audit`, 릴리스, 라이선스가 아직 없습니다.
- Matrix → 카카오톡은 텍스트(4000자 이하)와 이미지(JPEG/PNG/GIF/WebP, 20MB 이하, 설명 없이)만 됩니다. 답장은 일반 메시지로 전송됩니다.
- Matrix에서 한 수정, 삭제, 반응은 카카오톡에 반영되지 않습니다. 파일, 동영상, 음성도 보내지 않습니다.
- 이미 있는 채팅방에만 보낼 수 있습니다. 단체방과 오픈채팅 전송은 특히 불확실합니다.
- 이미지를 보내면 앱이 해당 채팅방을 열기 때문에 읽음 처리될 가능성이 큽니다.
- 전송 확인은 새로 생긴 내 메시지 행으로 판단합니다. 같은 순간 휴대폰에서 같은 글이나 다른 이미지를 보내면 혼동할 수 있습니다.
- 이모티콘은 설명 텍스트만 옮깁니다. 지원하지 않는 유형은 안내 메시지가 됩니다.
- 카카오톡 반응, 읽음 표시, 프로필 사진은 옮기지 않습니다. 방 이름은 만들 때 한 번만 정합니다. 입장·퇴장은 간단한 안내로만 표시합니다.
- 긴 메시지는 DB에 있는 앞부분만 옮깁니다.
- 첨부는 50MB까지입니다. homeserver의 업로드 제한이 더 작으면 그 메시지는 자리표시 안내가 됩니다. 링크가 만료됐거나 다섯 번 실패한 첨부는 다시 받지 않습니다.
- 수정은 텍스트만, 수정과 삭제 재확인은 최근 48시간만 합니다. "나에게서만 삭제"는 반영하지 않습니다.
- 비밀채팅은 지원하지 않습니다.
- 설치 시각보다 하루 넘게 오래된 메시지가 나중에 동기화되면 옮기지 않습니다.
- 메시지를 순서대로 처리하므로 homeserver가 응답하지 않거나 방을 만들 수 없으면 해결될 때까지 멈춥니다. 전송 확인 중(최대 20초 남짓)에는 수신도 기다립니다.

## 문제 해결

- `NotificationReferer is not set yet`: 6단계의 마지막 항목을 하세요.
- `unable to find user KAKAO_UID-is-not-set`: `.env`에 `KAKAO_UID`가 없습니다.
- `token acts as ...`: appservice YAML과 `.env`의 토큰이 다르거나 homeserver를 재시작하지 않았습니다.
- `KakaoTalk.db was replaced` 또는 `went backwards`: 앱을 다시 설치했거나 데이터를 복원한 경우입니다. 원인을 확인한 뒤 브리지 DB만 지웁니다. ADB 키는 남습니다. 기존 방은 다시 쓰지만 최근 메시지가 중복될 수 있습니다.

```sh
docker compose stop bridge
docker compose run --rm --no-deps --entrypoint sh bridge -c 'rm /state/bridge.db*'
docker compose up -d bridge
```

## 검증 상태

확인한 것:

- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`
- 사양에 실린 복호화·salt 테스트 벡터
- 가짜 KakaoTalk DB와 모의 homeserver를 쓴 통합 테스트
- 실제 Tuwunel v2.1.0 컨테이너를 쓴 통합 테스트(카카오톡과 기기는 가짜)
- Docker 이미지 빌드(arm64, Java 도우미 컴파일 포함), compose 설정, `init` 스크립트

**확인하지 못한 것:**

- 실제 카카오톡의 DB 스키마, 본인 사용자 ID 위치, 실데이터 복호화, 연락처 DB(`crypto_user_database`) 키
- Java 도우미의 실행. 컴파일만 했고 Android에서 돌린 적이 없습니다. 숨은 API(`startService`, `startActivityWithFeature`) 시그니처는 Android 14 기준 추정입니다.
- 텍스트·이미지 전송, 26.10의 `recipient_id` 요구, 이미지 전송 경로
- 수정과 삭제가 로컬 DB에 남는 방식, 첨부 JSON 형태, 첨부 링크 만료
- 앱이 쓰는 중인 WAL DB를 다른 컨테이너에서 읽기, 파일 권한
- Ubuntu의 binder 설정 스크립트, redroid 부팅, `adb_keys` 사전 등록, amd64 빌드

첫 실행 때 확인할 순서: `PRAGMA table_info` 결과, 브리지 시작 로그, 수신, 나에게 보내기 채팅으로 전송, 수정·삭제, 휴대폰 로그인 유지.

## 개발

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
cargo test --test tuwunel -- --ignored   # Docker 필요
```

Linux에서 Tuwunel 테스트를 돌리려면 `KMB_IT_BIND=0.0.0.0:0`을 설정합니다(테스트 동안 임시 포트가 외부에 열립니다).

## 비교

2026-11-27에 각 프로젝트의 소스와 문서를 읽고 정리했습니다. 어느 것도 실행해 보지 않았고, 이 브리지도 실제 카카오톡에서는 실행한 적이 없습니다. 각 항목은 코드나 문서에 적힌 내용입니다.

### Matrix 브리지

| | matrix-kakao-bridge | [mooo](https://github.com/frrad/mooo) | [kakaobridge](https://github.com/libhwang50/kakaobridge) | [kakao-beeper](https://github.com/RealLunarProductions/kakao-beeper) | [matrix-appservice-kakaotalk](https://matrix.org/ecosystem/bridges/kakaotalk/) |
|---|---|---|---|---|---|
| 카카오톡 접속 방식 | 공식 Android 앱 | 자체 LOCO 클라이언트 | 자체 LOCO·REST 클라이언트 | LOCO (Node 보조 프로세스) | node-kakao |
| 실행 환경 | privileged Android 컨테이너 | homeserver | homeserver, PostgreSQL | Beeper 계정 | homeserver |
| 언어 | Rust | Go | Go | Go, JavaScript | Python, Node |
| 라이선스 | 아직 없음 | MIT | AGPL-3.0 | MIT | AGPL-3.0 (목록 기준) |
| 수신 | 텍스트, 미디어 | 텍스트, 미디어 | 텍스트, 미디어 | 텍스트, 미디어 | 세부 내용 미확인 |
| 전송 | 텍스트, 이미지 | 텍스트, 이미지, 동영상, 음성, 파일 (일부) | 텍스트, 이미지, 동영상, 파일 | 텍스트, 미디어 (README에는 이미지만) | 세부 내용 미확인 |
| 과거 대화 가져오기 | 로컬 DB, 방당 50개 | 선택 설정 | 로그인 시 최근 메시지 | 새 방당 30개 | 미확인 |
| 수정·삭제 | 카카오톡 → Matrix | 양방향 (일부) | 카카오톡 → Matrix | 삭제를 Matrix에 반영 | 삭제 |
| 상태 | 실제 카카오톡 미검증 | pre-alpha | 개발 중, 마지막 커밋 2026-11-11 | 개발 중, 마지막 커밋 2026-11-11 | 목록에 obsolete로 표시 |

이 브리지를 고를 이유는 하나입니다. 프로토콜을 다시 구현하지 않고 공식 앱을 씁니다. 그렇다고 정지 위험이 낮다는 것이 확인된 것은 아닙니다. kakao-beeper의 README는 LOCO 접속이 카카오 약관 위반이며 계정이 제한될 수 있다고 밝힙니다.

### Matrix 브리지가 아닌 관련 도구

| 프로젝트 | 종류 | 동작 방식 |
|---|---|---|
| [Iris](https://github.com/dolidolih/Iris) | HTTP·WebSocket API를 제공하는 봇 백엔드 | 루팅한 Android에서 DB를 읽고 답장 전송 |
| [kakaotalk-bridge](https://github.com/rokrokss/kakaotalk-bridge) | AI 에이전트용 MCP 서버, 전송은 텍스트만 | redroid 태블릿의 공식 앱과 수정한 Iris |
| [openkakao-cli](https://github.com/JungHoonGhae/openkakao-cli) | macOS용 명령줄 도구 | 손쉬운 사용(Accessibility)으로 공식 Mac 앱 조작 |

## 참고한 프로젝트

코드는 [docs/protocol-spec.md](docs/protocol-spec.md)에 정리한 동작 설명을 바탕으로 새로 작성했으며, 아래 프로젝트의 코드를 복사하지 않았습니다. 동작을 알아낸 분들께 감사드립니다.

- [dolidolih/Iris](https://github.com/dolidolih/Iris), [dolidolih/irispy-client](https://github.com/dolidolih/irispy-client): DB, 복호화, 전송 인텐트, 첨부 키
- [rokrokss/kakaotalk-bridge](https://github.com/rokrokss/kakaotalk-bridge): 사용자 ID, 연락처 DB, referer, redroid 구성
- [jiru/kakaodecrypt](https://github.com/jiru/kakaodecrypt): 복호화 알고리즘과 테스트 벡터 (WTFPL)
- [storycraft/node-kakao](https://github.com/storycraft/node-kakao), [frrad/mooo](https://github.com/frrad/mooo), [libhwang50/kakaobridge](https://github.com/libhwang50/kakaobridge): 메시지 유형, 수정·삭제, 미디어
- [JungHoonGhae/openkakao-cli](https://github.com/JungHoonGhae/openkakao-cli): 미디어 주소
- [remote-android/redroid-doc](https://github.com/remote-android/redroid-doc), [Genymobile/scrcpy](https://github.com/Genymobile/scrcpy), [NetrisTV/ws-scrcpy](https://github.com/NetrisTV/ws-scrcpy), [AOSP](https://github.com/aosp-mirror/platform_frameworks_base): 실행 환경과 Android API

이 저장소의 라이선스는 아직 정하지 않았습니다.
