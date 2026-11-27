# matrix-kakao-bridge

[한국어](README.md)

A single-user bridge between KakaoTalk and Matrix. The official KakaoTalk app runs in a redroid container, logged in as a secondary device (tablet). A Rust bridge reads the app's SQLite databases into Matrix rooms, and text and images written in Matrix are sent by the app through `adb`.

> **This has never run against a real KakaoTalk.** Login, database reading, decryption (beyond published test vectors) and sending are all unverified on a device. Read [Verification status](#verification-status) first.

## Ban risk and Kakao policy

- Kakao offers no public messaging API for personal accounts. This bridge is unofficial, and Kakao may treat it as a breach of its terms and operating policy. **Your account can be restricted or permanently banned.** Check the terms yourself.
- There is no evidence that using the unmodified official app makes this safe. The virtual environment itself may be detected.
- Do not use it with an account you cannot afford to lose.

These limits reduce the risk and do not remove it:

- Only what the single owner MXID writes in a bridged room is sent. Events from anyone else are ignored.
- A send with an unknown result is never retried; the room is told. The same applies if the bridge restarts mid-send.
- A send counts as successful only once its row appears in `chat_logs`.
- Sends are at least 3 s apart by default (minimum 2 s), the queue holds 20, and a message queued for more than 5 minutes is dropped.
- Backfill only reads the local database, 50 messages per chat by default.

## Layout

```
redroid (official KakaoTalk) ── /data volume ──> bridge ──> Tuwunel (appservice API)
        ^                                          |
        └──────────── adb (private network) ───────┘
```

| Path | Content |
|---|---|
| `src/kakao.rs`, `src/crypto.rs` | Reading KakaoTalk databases and preferences (read-only), decryption |
| `src/engine.rs` | Ingest, sending, edits and deletes, processed in order by one task |
| `src/appservice.rs`, `src/matrix.rs` | Homeserver side |
| `src/device.rs` | `adb` calls |
| `src/state.rs` | Bridge-owned SQLite (dedupe, cursor, send queue) |
| `helper/SendHelper.java` | Send helper run on Android with `app_process` |

Why there is one Java file: KakaoTalk's reply service takes the text as a `RemoteInput` result (ClipData), which `am` cannot build. It is compiled in a Docker build stage, which downloads the Android 34 platform from Google, so building means accepting the Android SDK license.

## Requirements

- A dedicated Ubuntu 24.04 VM. The redroid container is `privileged`; keep other services off the machine. An arm64 host is the safer choice because of KakaoTalk's native libraries (x86_64 is untested).
- Docker with the Compose plugin
- A Tuwunel homeserver (checked with v2.1.0, federation off) and the owner's account
- `adb` and [scrcpy](https://github.com/Genymobile/scrcpy) on your computer
- Your phone with KakaoTalk installed

## Setup

### 1. Host

```sh
sudo ./scripts/setup-host.sh
```

Installs the `binder_linux` module and loads it at boot.

### 2. Appservice registration

```sh
cp appservice/kakao.example.yaml appservice/kakao.yaml
cp appservice/doublepuppet.example.yaml appservice/doublepuppet.yaml
openssl rand -hex 32   # a fresh value per token
```

- Fill in every `CHANGE_ME_*`. If your server name is not `droak.sh`, change the regexes too.
- `url` in `kakao.yaml` is how the homeserver reaches the bridge. Keep `http://127.0.0.1:29318` if the homeserver runs directly on the same host.
- Put both files in Tuwunel's appservice directory (`appservice_dir` or `TUWUNEL_APPSERVICE_DIR`) and restart it.

If the homeserver is a container, join its network with a `docker-compose.override.yml`, set `url` to `http://bridge:29318` and `KMB_HOMESERVER_URL` to `http://<homeserver service name>:8008`.

```yaml
services:
  bridge:
    networks: [kakao, matrix]
networks:
  matrix:
    external: true
    name: <homeserver network name>
```

From the bridge container, a homeserver on the host is reachable as `http://host.docker.internal:8008`, unless it only binds to `127.0.0.1`.

Whoever holds the `as_token` in `doublepuppet.yaml` can act as the owner. Treat it like a password.

### 3. Environment file

```sh
cp .env.example .env
chmod 600 .env
```

Leave `KAKAO_UID` empty for now. Put your computer's `~/.android/adbkey.pub` into `OPERATOR_ADBKEY_PUB` (run `adb start-server` once if the file is missing). The bridge refuses to start on a `KMB_` setting it does not know.

### 4. Start redroid and open the screen

```sh
docker compose -f docker-compose.yml -f docker-compose.login.yml up -d --build redroid
```

On your computer:

```sh
ssh -N -L 5555:127.0.0.1:5555 user@server   # keep open
adb connect localhost:5555
scrcpy -s localhost:5555
```

ADB port 5555 is open only while the login compose file is included, and only on the server's `127.0.0.1`. **Never publish it.** An authorised ADB client has root and the whole account. Also check once that an unknown key is rejected (whether this image enforces `ro.adb.secure=1` is untested).

### 5. Install KakaoTalk

The repository neither ships nor downloads the APK. The recommended way is to copy the Play-installed APKs from your phone over USB.

```sh
adb -d shell pm path com.kakao.talk        # for every path listed
adb -d pull <path>                          # pull it, then
adb -s localhost:5555 install-multiple *.apk
```

- Check with `apksigner verify --print-certs` that the signer matches your phone's.
- The phone's split APKs must match redroid's CPU architecture.
- Keep updates manual. Version 26.10 changed how sending works.

### 6. Log in as a secondary device

> **Warning: on the login screen choose "다른 기기와 함께 사용" (use with another device).** If it is missing, or the app asks to move your primary device, **stop there.** Continuing can log KakaoTalk out on your phone.

- Tablet settings do not guarantee the option appears.
- Declining chat restore is recommended.
- Right after logging in, confirm the phone is still logged in.
- An account reportedly allows one mobile secondary device. An existing tablet would be logged out.

Then:

- Keep notifications on and exempt KakaoTalk from battery optimisation.
- Leave the app outside any chat (home screen).
- **Receive one message from someone else** in an unmuted room. Until then there is no `NotificationReferer` and sending fails.

### 7. Start the bridge

```sh
docker compose exec redroid stat -c %u /data/data/com.kakao.talk
```

Put the number into `KAKAO_UID` in `.env`, then start everything. This also closes port 5555.

```sh
docker compose up -d --build
docker compose logs -f bridge
```

Each chat gets a Matrix room; the owner is the only person invited and is joined automatically. Senders appear as `@kakao_<id>` ghosts and your own messages appear as you through double puppeting. **Keep the rooms unencrypted.** Encrypted messages are not sent; a notice says so.

## Privileges

| Container | User | Why |
|---|---|---|
| `bridge` | KakaoTalk's app uid | Must match the owner of the database files. Not root, no capabilities, read-only root filesystem |
| `init` | root, no network | Writes Android's `adb_keys` and chowns the state volume, then exits |
| `redroid` | privileged | Required to run Android in a container |

The Android volume is mounted read-write in the bridge because SQLite WAL readers need to write `-shm`. The bridge opens databases read-only, but a bug would have enough access to damage app data. The state volume holds the ADB key and the text of sends that are not yet settled.

## Limits

- Matrix to KakaoTalk carries text (up to 4000 characters) and images (JPEG/PNG/GIF/WebP, up to 20 MB, no caption). Replies are sent as plain messages.
- Edits, deletions and reactions made in Matrix do not reach KakaoTalk. Files, video and audio are not sent.
- Only existing chats can receive messages. Group and open chat sending is especially uncertain.
- Sending an image makes the app open that chat, which probably marks it read.
- Confirmation looks for a new row of yours. Sending the same text, or another image, from the phone at the same moment can confuse it.
- Stickers become their description text. Unsupported types become a notice.
- KakaoTalk reactions, read receipts and profile pictures are not bridged. Room names are set once. Joins and leaves are generic notices.
- Long messages are cut to what the database holds.
- Attachments are limited to 50 MB. If the homeserver's upload limit is lower, the message becomes a placeholder. Expired links and attachments that failed five times are not fetched again.
- Only text edits are bridged, and edits and deletes are rechecked for 48 hours. "Delete for me" is ignored.
- Secret chats are unsupported.
- Messages synced later that are more than a day older than the installation are skipped.
- Processing is sequential: if the homeserver is unreachable or a room cannot be created, ingest waits. It also waits while a send is being confirmed (a little over 20 s at most).

## Troubleshooting

- `NotificationReferer is not set yet`: do the last item of step 6.
- `unable to find user KAKAO_UID-is-not-set`: `KAKAO_UID` is missing from `.env`.
- `token acts as ...`: tokens differ between the YAML files and `.env`, or the homeserver was not restarted.
- `KakaoTalk.db was replaced` or `went backwards`: the app was reinstalled or its data restored. After checking why, delete only the bridge database. The ADB key stays. Rooms are reused, though recent messages may be duplicated.

```sh
docker compose stop bridge
docker compose run --rm --no-deps --entrypoint sh bridge -c 'rm /state/bridge.db*'
docker compose up -d bridge
```

## Verification status

Checked:

- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`
- The decryption and salt test vectors in the spec
- Integration tests with a fixture KakaoTalk database and a mock homeserver
- An integration test against a real Tuwunel v2.1.0 container (KakaoTalk and the device are fakes)
- Docker image build (arm64, including compiling the Java helper), compose configuration, the `init` script

**Not checked:**

- The real database schema, where the own user id lives, decryption of real data, the contact database (`crypto_user_database`) key
- Running the Java helper. It compiles and has never run on Android. The hidden API signatures (`startService`, `startActivityWithFeature`) are assumptions for Android 14.
- Text and image sending, the 26.10 `recipient_id` requirement, the image send path
- How edits and deletes appear in the local database, attachment JSON shapes, attachment link expiry
- Reading a WAL database from another container while the app writes, and file permissions
- The Ubuntu binder script, redroid boot, pre-provisioned `adb_keys`, an amd64 build

Suggested order on first run: `PRAGMA table_info` output, bridge startup log, receiving, sending to your own memo chat, edit and delete, phone still logged in.

## Development

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
cargo test --test tuwunel -- --ignored   # needs Docker
```

On Linux the Tuwunel test needs `KMB_IT_BIND=0.0.0.0:0`, which exposes a temporary port while it runs.

## Alternatives

| Project | Summary |
|---|---|
| [frrad/mooo](https://github.com/frrad/mooo) | Secondary-device protocol research, a Go client and an early Matrix bridge (MIT) |
| [libhwang50/kakaobridge](https://github.com/libhwang50/kakaobridge) | mautrix-go bridgev2 bridge speaking the LOCO protocol directly (AGPL-3.0) |
| [RealLunarProductions/kakao-beeper](https://github.com/RealLunarProductions/kakao-beeper) | mautrix-go bridge for Beeper with a Node LOCO sidecar (MIT) |
| [dolidolih/Iris](https://github.com/dolidolih/Iris) | Bot backend on Android that watches the KakaoTalk database and sends replies |
| [rokrokss/kakaotalk-bridge](https://github.com/rokrokss/kakaotalk-bridge) | Plugin connecting KakaoTalk on a virtual device to an AI agent |
| [JungHoonGhae/openkakao-cli](https://github.com/JungHoonGhae/openkakao-cli) | CLI driving chats through the official macOS app |
| [matrix-appservice-kakaotalk](https://src.miscworks.net/fair/matrix-appservice-kakaotalk) | Old node-kakao based Matrix bridge, obsolete ([listing](https://matrix.org/ecosystem/bridges/kakaotalk/)) |

## Credits

The code was written from the behaviour described in [docs/protocol-spec.md](docs/protocol-spec.md); no code was copied from these projects. Thanks to the people who worked the behaviour out.

- [dolidolih/Iris](https://github.com/dolidolih/Iris), [dolidolih/irispy-client](https://github.com/dolidolih/irispy-client): databases, decryption, send intents, attachment keys
- [rokrokss/kakaotalk-bridge](https://github.com/rokrokss/kakaotalk-bridge): user id, contact database, referer, redroid setup
- [jiru/kakaodecrypt](https://github.com/jiru/kakaodecrypt): decryption algorithm and test vectors (WTFPL)
- [storycraft/node-kakao](https://github.com/storycraft/node-kakao), [frrad/mooo](https://github.com/frrad/mooo), [libhwang50/kakaobridge](https://github.com/libhwang50/kakaobridge): message types, edits and deletes, media
- [JungHoonGhae/openkakao-cli](https://github.com/JungHoonGhae/openkakao-cli): media URLs
- [remote-android/redroid-doc](https://github.com/remote-android/redroid-doc), [Genymobile/scrcpy](https://github.com/Genymobile/scrcpy), [NetrisTV/ws-scrcpy](https://github.com/NetrisTV/ws-scrcpy), [AOSP](https://github.com/aosp-mirror/platform_frameworks_base): runtime and Android APIs

No license has been chosen for this repository yet.
