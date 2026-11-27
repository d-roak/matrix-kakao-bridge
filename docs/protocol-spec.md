# KakaoTalk (redroid) to Matrix bridge: factual spec

Compiled 2026-11-27 by reading source. Nothing was run against a device, no test was executed.

Confidence tags:
- **[src]** read in project source code.
- **[doc]** claimed in a project's docs, issue or comment (their measurement, not ours).
- **[inf]** my inference.
- **[UNVERIFIED]** no evidence, or conflicting evidence.

## 0. Sources, pins, licenses

| Source | Pin / state | License | Reuse note |
|---|---|---|---|
| dolidolih/Iris | main `65be765` (v0.34, 2026-11-07); PR #135 head `97b6b5b` (open); issue #134 (open) | Repo metadata says GPL-3.0. README says own code is MIT and the GPL file was removed. Both LICENSE-MIT and LICENSE-GPLv3.0 present | Ambiguous. Treat as GPL-3.0: reimplement from behaviour, copy nothing |
| rokrokss/kakaotalk-bridge | HEAD, 2026-10-28 | MIT; its NOTICE says `iris/CollectorSender.kt` is GPL-3.0 derived and the built APK is GPL-3.0 | |
| jiru/kakaodecrypt | `fb3a144` | WTFPL | Test vectors |
| storycraft/node-kakao | HEAD (stale, 2023) | MIT | Type codes, attachment keys (LOCO protocol, not local DB) |
| frrad/mooo | HEAD 2026-11-26 | MIT | Protocol research: edit/delete, media |
| libhwang50/kakaobridge | HEAD 2026-11-11 | AGPL-3.0 | Protocol notes. Read only |
| JungHoonGhae/openkakao-cli | HEAD | MIT | Media URL fallback; 26.10 macOS issues (not Android relevant) |
| dolidolih/irispy-client | HEAD | none detected [UNVERIFIED] | Attachment key hints |
| remote-android/redroid-doc | HEAD | README: redroid Apache-2.0, kernel modules GPL-2.0; GitHub detects none | |
| Genymobile/scrcpy | v5.0.1 | Apache-2.0 | |
| NetrisTV/ws-scrcpy | HEAD | MIT | |
| aosp-mirror/platform_frameworks_base | main | Apache-2.0 | RemoteInput, `am` option parsing |

## 1. Databases

### 1.1 Paths

App data root in Android: `/data/data/com.kakao.talk/` (same as `/data/user/0/com.kakao.talk/`). Iris optionally prefers `/data_mirror/data_ce/null/0/com.kakao.talk/` when env `KAKAOTALK_APP_UID` is set [src] (despite the name, the value is used as the path segment).
With compose mounting a volume at `/data`, the bridge sees `<volume>/data/com.kakao.talk/...` [inf].

| File (relative to app root) | Content | Needed |
|---|---|---|
| `databases/KakaoTalk.db` | `chat_logs`, `chat_rooms`, `chat_threads` | yes |
| `databases/KakaoTalk2.db` | `open_chat_member`, `open_link`, `open_profile`, `chat_log_meta`, `recommended_friends`, older `friends` | yes |
| `databases/multi_profile_database.db` | Iris attaches it; no needed query found | no |
| `databases/crypto_user_database` | SQLCipher: `user`, `talk_channel` (names) | yes for 1:1 names on current versions |
| `databases/crypto_database` | SQLCipher: `chat_log_search(id, searchable_text)`; key is in Android Keystore | no |
| `files/datastore/LocalUser_DataStore.pref.preferences_pb` | own user id | yes |
| `files/datastore/Feature_DataStore.pref.preferences_pb` | seed for crypto_user_database | yes |
| `files/datastore/Hardware.preferences_pb` | `NotificationReferer`, `d_id` (26.10+) [doc PR135] | yes for send |
| `shared_prefs/KakaoTalk.hw.perferences.xml` | same, before 26.10 (misspelling "perferences" is real) | fallback |

The DBs are live WAL databases [src/doc]. Reader rules [inf]:
- Open read-only. Never use `immutable=1` (it ignores the WAL). Never checkpoint, vacuum or write. Iris has a purge function that deletes `chat_logs` rows; do not replicate.
- A read-only WAL connection needs `-wal` and `-shm` readable (SQLite may need write access to `-shm`). Bridge and redroid must share one kernel and a real local filesystem (shared mmap and POSIX locks).
- Open per poll or detect inode change (reinstall, restore). kakaotalk-bridge uses `st_dev:st_ino` as database identity and stops if it changes or `MAX(_id)` goes backwards [src].
- Files belong to the KakaoTalk app uid; the reader needs root or matching uid/ACL.
- For SQLCipher files Iris and kakaotalk-bridge differ: Iris copies main + `-wal` to a private dir and opens the copy; kakaotalk-bridge opens the source read-only with a corruption handler that never deletes [src]. A naive copy can be torn; verify by reading `sqlite_master` and retry.

### 1.2 `chat_logs`

Columns seen in source/spec [src]: `_id`, `id`, `type`, `chat_id`, `user_id`, `message`, `attachment`, `created_at`, `deleted_at`, `client_message_id`, `prev_id`, `referer`, `supplement`, `v`; `thread_id` is optional (code checks for existence). No schema dump was found, so SQL types and the full column set are [UNVERIFIED]. Run `PRAGMA table_info` at startup and fail loudly on a missing column.

- `_id`: local autoincrement-style integer. Poll cursor.
- `id`: server log id (64-bit snowflake). Stable message identity; reply, delete, edit and reaction references use it. Keep as i64; it exceeds 2^53.
- `created_at`: epoch seconds [src].
- `attachment`, `supplement`: may be NULL, `''`, `'{}'`, or ciphertext that decrypts to the literal `null` [src, Iris issue #121 and code comment].
- `v`: plaintext JSON. Keys used: `enc` (int), `origin` (string), `isMine` (bool).
- `origin` values [src/doc]: `MSG`, `WRITE`, `SYNCMSG`, `MCHATLOGS`, `SYNCDLMSG`, `SYNCMODMSG`, `SYNCREWR` (open chat blind), `NEWMEM`, `DELMEM`, `FEED`, others. Treat the set as open: log unknown values, do not guess.

### 1.3 `chat_rooms`

Columns [src]: `id`, `type`, `link_id` (NULL/0 for non-open), `active_member_ids` (JSON array of ids), `members` (JSON array; used by kakaotalk-bridge and kakaodecrypt's guesser), `private_meta` (plaintext JSON, optional `name` = custom room title), `last_log_id`, `last_updated_at`, `last_message` (encrypted per kakaodecrypt).
`type` strings seen: `DirectChat`, `MultiChat`, `PlusChat`, `MemoChat`. Open chat type strings [UNVERIFIED].

Room name resolution [src]: `private_meta.name`; else if `link_id`, `KakaoTalk2.open_link.name`; else join member names excluding self (`MemoChat` = self chat).

### 1.4 People

`friends`: Iris code comment says removed since KakaoTalk 26.7.2 [doc]. Older schema: `id`, `name`, `enc`, plus encrypted `uuid`, `phone_number`, `raw_phone_number`, `profile_image_url`, `full_profile_image_url`, `original_profile_image_url`, `status_message`, `v`, `board_v`, `ext`, `nick_name`, `contact_name` [src kakaodecrypt]. Check with `sqlite_master`.

`KakaoTalk2.open_chat_member` [src]: `_id`, `link_id`, `user_id`, `nickname`*, `profile_image_url`*, `original_profile_image_url`*, `privilege`, `enc`. (* encrypted, key seed = **own** user id, `enc` from the row.) Query by `(link_id, user_id)` newest `_id`; open chat ids are per room [doc kakaobridge]. Iris says on current versions this table also holds many non-open members [doc].

`KakaoTalk2.open_link` [src]: `id`, `name`, `url`, `image_url`, `member_limit`, `searchable`, `description`.
`KakaoTalk2.open_profile`: `link_id`, `o_profile_image_url` [src irispy-client].
`KakaoTalk2.recommended_friends`: `user_id`, `nick_name`, `enc` [src].
`KakaoTalk2.chat_log_meta` [src]: `log_id` (= `chat_logs.id`), `type`, `content`. `type = 2` is reactions: `{"rx":[{"k":..,"o":"emoticon id","c":count,"a":{locale:label}}]}`. Plaintext in Iris. (Iris README also says the join key is `_id` on some build: conflict, [UNVERIFIED].)

`crypto_user_database` [src]: `user(id, nickname, friend_nickname, contact_name, relation, profile_image_url)`, `talk_channel(id, chat_id, name)`. Display name: if `relation != 9`, first non-blank of `friend_nickname`, `contact_name`; else `nickname`. Seen by kakaotalk-bridge on 26.8.2 [doc].

Name lookup order: non-open rooms: `crypto_user_database` (user, then talk_channel keyed by id + chat_id), then legacy tables. Open rooms: `open_chat_member`.

Note: Iris README also describes a `database_encrypted/` + `db2.sqlite` layout with `room`/`member` tables and an EC-key wrapped DB. This contradicts the current Iris code; ignored as [UNVERIFIED] / likely stale or wrong.

### 1.5 New, edited, deleted

**New**: `SELECT ... FROM chat_logs WHERE _id > :cursor ORDER BY _id LIMIT n`.
- Persist the cursor only after the Matrix send is committed. Iris advances before processing and loses rows (issue #119); it previously also stalled on one bad row. Required behaviour: a bad row becomes an explicit placeholder/dead-letter, then advance.
- Dedupe on `id` (and `chat_id`): history sync can insert older server messages with new `_id` [inf].
- Iris by default drops `SYNCMSG` and `MCHATLOGS` rows [src]. Those are catch-up rows, so after downtime they may be the only copy. Process them and dedupe by `id` [inf]. kakaotalk-bridge reads everything [doc].
- `type = 0` rows are feeds (JSON in decrypted `message`, field `feedType`). Not chat text.

**Delete for everyone** (two signals):
1. A separate marker row: `origin` `SYNCDLMSG` (by writer) or `SYNCMODMSG` per Iris (by admin), `deleted_at > 0`, `type = 0`, decrypted message JSON `{logId, hidden, targetRevision?}`; the original row remains with plaintext content [src Iris].
2. Protocol-level: the target log gets bit `0x4000` (16384) added to `type` (text 1 becomes 16385), its attachment gains `lastFeedId`, and a type-0 feed `{"feedType":14,"logId":target,"hidden":true}` appears [doc mooo, kakaobridge; node-kakao constant]. kakaobridge saw no live push for a delete in its setup.

**Conflict**: Iris classifies `SYNCMODMSG` as admin deletion and calls bit 16384 the "open chat bit". Three independent protocol sources say `SYNCMODMSG` = edit (feedType 25), `SYNCDLMSG` = delete (feedType 14), and 0x4000 = deleted. Iris's own OpenAPI text pairs writer=feedType14, admin=feedType25, consistent with the number but not the meaning. **Do not follow Iris here.** Dispatch on `feedType`, not `origin`:
- `feedType 14`: redact target `logId`.
- `feedType 25`: edit target `logId`, revision `targetRevision`.
- `type & 0x4000`: deleted; never forward content. Strip the bit to get the base type.

**Edit**: server model: same `logId`, new text in place, `revision` increments from 0; the notice is a type-0 row with `{"logId":target,"targetRevision":n,"hidden":true,"feedType":25}` [doc mooo, kakaobridge, Android 26.8.2 clients for mooo]. **How the Android local DB stores it is [UNVERIFIED]**: whether `chat_logs.message` is updated in place, and where `revision` lives (`v`? `supplement`? another column?). Plan: on a feed-25 row, re-read the target by `id`, decrypt, compare with the stored hash, emit `m.replace`. Confirm on a real device.

Also re-scan a recent window (for example rows touched in the last 24-48 h; Kakao's edit window is 24 h, delete default 24 h [doc mooo]) comparing `type`, `deleted_at`, and a hash of ciphertext, in case an update produces no new row [inf].

"Delete only for me" leaves no server trace [doc]; local effect [UNVERIFIED] (row may vanish).

Open chat host "hide" is `SYNCREWR` [doc Iris].

### 1.6 Replies and threads

Type 26 with decrypted attachment `{src_logId, src_userId, src_type, src_message, src_linkId?, attach_only, attach_type, src_mentions}`. Threads: `thread_id` column, or decrypted `supplement.threadId` [src Iris].

### 1.7 Own user id and own messages

Own id, in order:
1. `LocalUser_DataStore.pref.preferences_pb`, keys `memochat_user_id`, `old_user_id` (int64). All positive values must agree on exactly one id [src kakaotalk-bridge; doc: checked against a real account]. **On 26.10 [UNVERIFIED].**
2. `SELECT user_id FROM chat_logs WHERE v LIKE '%"isMine":true%' ORDER BY _id DESC LIMIT 1` [src both].
3. Validate: decrypt a few `open_chat_member.nickname` rows (`enc>0`) with the candidate; PKCS7 valid and UTF-8 without control characters [src kakaotalk-bridge].

Never use 0 as fallback: the salt becomes all zeros and decryption fails quietly.

Own message: `user_id == own_id` (primary), `v.isMine == true` and `origin == "WRITE"` (hints; `isMine` may be absent on synced rows [inf]).

DataStore Preferences protobuf [src]: file = repeated field 1 (map entry); entry field 1 = key string, field 2 = Value message; Value field 4 (tag byte 0x20) = int64 varint, field 5 (tag 0x2A) = string.

## 2. Field encryption

### 2.1 Which columns, which seed

| Table | Columns | user id for salt | enc source |
|---|---|---|---|
| `chat_logs` | `message`, `attachment`, `supplement` | **row `user_id`** (sender) | `v.enc` |
| `open_chat_member`, `recommended_friends`, `friends` | nickname/name/url fields listed in 1.4 | **own id** | row `enc` |
| `chat_rooms.last_message` | | own id per kakaodecrypt | `v.enc` [UNVERIFIED for current versions] |

### 2.2 Algorithm [src: Iris `KakaoDecrypt.kt`, kakaodecrypt.py agree]

1. If `enc == 0`: value is plaintext (Iris behaviour; kakaodecrypt would derive a key. Iris's rule is [UNVERIFIED] against real data). Also pass through empty, `{}`, `[]`.
2. **Salt** (16 bytes): if `user_id <= 0`: reject (upstream uses 16 zero bytes; do not). Else `s = PREFIX[enc] + decimal(user_id)`, truncate to 16 characters, right-pad with NUL to 16. `enc` outside 0..31: error.

PREFIX, index 0..31:

```
 0 ""        1 ""        2 "12"      3 "24"      4 "18"      5 "30"      6 "36"      7 "12"
 8 "48"      9 "7"      10 "35"     11 "40"     12 "17"     13 "23"     14 "29"     15 "isabel"
16 "kale"   17 "sulli"  18 "van"    19 "merry"  20 "kyle"   21 "james"  22 "maddux" 23 "tony"
24 "hayden" 25 "paul"   26 "elijah" 27 "dorothy" 28 "sally" 29 "bran"   30 "extr.ursra" 31 "veil"
```
Index 30 is computed upstream as `dict1[830819 mod 54] + "." + dict2[(830819+31) mod 57]` over two fixed word lists. I evaluated that from the lists in Iris source: `extr.ursra`. Confirm with the enc=30 vector below.

3. **Password**: the 16 bytes `16 08 09 6F 02 17 2B 08 21 21 0A 10 03 03 07 06`. Treat each as an ASCII char, append one NUL char, encode UTF-16BE: 34 bytes (`00 16 00 08 ... 00 06 00 00`).
4. **KDF**: PKCS#12 v1 (RFC 7292 appendix B) with SHA-1, diversifier ID = 1 (key material), iterations = 2, output 32 bytes.
   - D = 64 bytes of 0x01. S = salt repeated to 64 bytes. P = password repeated to 64 bytes. I = S‖P.
   - For block i = 1, 2: A = SHA1(D‖I), then A = SHA1(A) once more (2 hashes total). B = A repeated to 64 bytes. Each 64-byte chunk of I becomes (chunk + B + 1) mod 2^512, big endian.
   - Key = first 32 bytes of A1‖A2.
5. **IV** (fixed): `0F 08 01 00 19 47 25 DC 15 F5 17 E0 E1 15 0C 35`.
6. **Cipher**: AES-256-CBC. Input is standard base64 of the ciphertext. PKCS#7 padding; require 1 <= pad <= 16 and every pad byte equal (upstream only checks the last byte). Output UTF-8.
7. Cache keys by (enc, user_id).

Failure policy: Iris returns the ciphertext on failure [src]. The bridge must instead surface an error and never post ciphertext to Matrix.

### 2.3 Test vectors (from `kakaodecrypt.test.py`, WTFPL; not executed by me)

Decrypt, `(user_id, enc, base64) -> plaintext`:

| user_id | enc | ciphertext | plaintext |
|---|---|---|---|
| 216658451 | 17 | `UHVw8VBhUhdbIFTlvdBXdA==` | `Hey friends!` |
| 240440409 | 22 | `pBO6rG5DQmOOfRwyoV6nqw==` | `ㄱㅇㄷ` |
| 195847548 | 24 | `IICZJO/83CXZWZhNmiWmHg==` | `It's ok` |
| 283456151 | 26 | `gYKexDBLvO7OwDqjD58LlQ==` | `i have lasers` |
| 77289285161409090 | 26 | `6ooWLeWv/zcVSNsm8X44SOqc/Yg9u2wYe9HolLxmLOw=` | `끙끙거리면서` |
| 749346 | 27 | `rB5tNoqR5OWeuvC4OC3shQ==` | `ㅋㅋ` |
| 16996603 | 28 | `Q8VGaqRdqzOor5W6xn27jZJSEx1I8Z4fhUP4M8eguyc=` | `ㅋㅋㅋㅋㅋㅋㅋㅋ` |
| 3569453 | 29 | `8lcerV0hiB3p/oo44pgBZQ==` | `ㅇㅋ` |
| 6760637124146206193 | 30 | `sF1bOvuVAJVY7BWQ0m17Xg==` | `Hi` |
| 387216304 | 31 | `RcrN4TWyfEL0p6O+yWtOpw==` | `홍` |

Salt, `(user_id, enc) -> salt` (NUL padding omitted): (1234,0)->`1234`; (1234,1)->`1234`; (1234,2)->`121234`; (1234,3)->`241234`; (1234,9)->`71234`; (1234,15)->`isabel1234`; (1234,22)->not in file; (216658451,17)->`sulli216658451`; enc 42 -> error; user_id 0 or -1 -> 16 NULs. The file covers enc 0..21 with id 1234.
The file has one more case (id 1234, enc 1, input of 24 NUL characters returns the input unchanged); it exercises empty base64 decode, do not copy that behaviour.

No test vector for the PKCS#12 key bytes or for crypto_user_database exists in these projects.

### 2.4 crypto_user_database key [src Iris + kakaotalk-bridge, agree]

Read `Feature_DataStore.pref.preferences_pb`:
- If `userDbPassPhraseWhenFailed` (string) is non-empty: base64-decode, must be 32 bytes; that is the passphrase (kakaotalk-bridge only; Iris ignores it).
- Else `userDbPassPhraseSalt` (int64, `seed`): salt = UTF-8 of `"se" + seed + "ed"`, truncated/zero-padded to 16 bytes. Password = bytes `4,15,81,123,77,5,23,99,2,111,10,31,54,29,109,97` (as chars). K = PBKDF2-HMAC-SHA256(password, salt, 4096, 32). (Iris accepts seed 0; kakaotalk-bridge rejects it.)
- Open with SQLCipher 4 defaults passing the 32 raw bytes as a **passphrase** (`sqlite3_key_v2(db,"main",K,32)`), so SQLCipher runs its own KDF (256000, HMAC-SHA512). Not the `x'..'` raw-key form [doc Iris]. In Rust: rusqlite with bundled SQLCipher, call the C key function; a `PRAGMA key = '...'` string cannot carry arbitrary bytes safely [inf].

## 3. Sending

### 3.1 Critical: `am` alone cannot send text

KakaoTalk's reply path takes the text from an Android RemoteInput result. RemoteInput stores it in the intent's **ClipData**, not in extras [src AOSP `RemoteInput.addResultsToIntent`]:
- ClipData label `android.remoteinput.results`, MIME `text/vnd.android.intent`, one item holding a nested Intent;
- nested Intent extra `android.remoteinput.resultsData` = Bundle { `reply_message`: CharSequence }.

`am`'s option parser (AOSP `Intent.parseCommandArgs`, main) has no ClipData option and no way to nest an Intent or Bundle. No project found that sends via `am`. Whether KakaoTalk also accepts a plain `--es reply_message` is [UNVERIFIED], and unlikely.

**So `adb shell` must launch a small helper dex** (`CLASSPATH=/data/local/tmp/helper.jar app_process / <MainClass> ...`), run as root. That is still "adb shell commands". Both Iris and kakaotalk-bridge do exactly this (long-running server variant).

### 3.2 Text intent [src Iris `Replier`, kakaotalk-bridge `CollectorSender`]

- Component: `com.kakao.talk/com.kakao.talk.notification.NotificationActionService`
- Action: `com.kakao.talk.notification.REPLY_MESSAGE`
- Extras: `noti_referer` (String), `chat_id` (long), `is_chat_thread_notification` (boolean), `thread_id` (long, only when true), and on 26.10+ `recipient_id` (long)
- RemoteInput result key `reply_message`
- Delivery: `IActivityManager.startService(caller=null, intent, resolvedType=null, requireForeground=false, callingPackage="com.android.shell", [featureId=null,] userId=0)` via `ServiceManager.getService("activity")`. Signature varies by Android version (Android 11+ has the featureId argument). kakaotalk-bridge requires the returned ComponentName to equal the target, otherwise failure.
- `noti_referer`: read at send time. KakaoTalk writes it only after it has shown its first message notification; without it the send is rejected [doc kakaotalk-bridge, real account]. To bootstrap: leave the app outside any chat and receive one message from someone else in a non-muted room. Iris falls back to the literal `"Iris"`; whether that works is [UNVERIFIED]. Fail loudly instead.
- Only existing chats. Sends to rooms without a recent notification, group and open chats: not verified by kakaotalk-bridge.
- Length cap used by kakaotalk-bridge: 4000 UTF-16 units, no NUL.
- Rate: serialise sends with a delay (Iris has a configurable gap; kakaotalk-bridge caps 30/min). Safe limits [UNVERIFIED].
- No quote-reply (type 26) via this path. `thread_id` is a thread, not a quote [doc].

### 3.3 26.10 changes (issue #134, PR #135)

1. `recipient_id` = logged-in account's user id. `NotificationActionService.onHandleIntent` silently drops intents whose `recipient_id` is `<= 0` or fails an account check, after the referer check [doc: issue author's decompilation]. Older versions ignore it.
2. `NotificationReferer` and `d_id` moved from the XML to `files/datastore/Hardware.preferences_pb` (string values, protobuf layout in 1.7). Read DataStore first, XML as fallback only if the DataStore value is absent; a leftover XML may be stale.
3. Verification: issue author on SM-N900S Android 11 with a v0.32-or-earlier based patch; PR on arm64 Android 13 with the change on a v0.32 base. The PR's main-based build was only unit-tested. **Not verified on redroid or Android 14.** PR is unmerged.
4. kakaotalk-bridge HEAD still reads only the XML and sends no `recipient_id`: it will not send on 26.10 [inf from source].

### 3.4 Images [src Iris `Replier` / `MediaReply`]

1. Write files to `/sdcard/Android/data/com.kakao.talk/files/` (volume: `<volume>/media/0/Android/data/com.kakao.talk/files/` [inf]). Writing via host volume bypasses Android's storage layer; ownership may be wrong. Prefer `adb push`. Use a sanitised unique filename; the filename is what recipients see for files.
2. Broadcast `android.intent.action.MEDIA_SCANNER_SCAN_FILE` with data = `file://` URI.
3. Start activity: action `android.intent.action.SEND_MULTIPLE`, package `com.kakao.talk`, type `image/*` (`video/*`, `audio/*`, `*/*`), extra `android.intent.extra.STREAM` = ArrayList<Uri> of file URIs, `key_id` (long chat id), `key_type` (int 1), `key_from_direct_share` (boolean true), flags NEW_TASK | CLEAR_TOP. No component given. (Non-image kinds are main-branch code; behaviour on devices [UNVERIFIED].) No `recipient_id` is set here; whether 26.10 needs anything for this path is **[UNVERIFIED]** (#135 only touches the service path).

With `am`: it has no Uri-array extra, so SEND_MULTIPLE cannot be expressed. A single-image variant would be:
`am start -a android.intent.action.SEND -p com.kakao.talk -t 'image/*' --eu android.intent.extra.STREAM file:///sdcard/... --el key_id <id> --ei key_type 1 --ez key_from_direct_share true -f 0x14000000`
**[UNVERIFIED, no project does this]**. Use the helper for parity.

Side effects [inf]: this opens the chat UI (likely marks it read, and an open chat suppresses later notifications). Send HOME afterwards. Behaviour with screen off / lock screen [UNVERIFIED]. kakaotalk-bridge declined to implement image send for these reasons [doc].

### 3.5 Quoting and user pitfalls

- `adb shell` joins its arguments and the device shell re-parses them. Never interpolate message text or filenames. Pass only validated integers plus a pushed payload file (or base64, `[A-Za-z0-9+/=]` only) to the helper; helper reads and deletes the file. Do not put the text in argv or logs.
- Under Rust, avoid a host shell (`Command` with args), but device-side quoting still applies.
- Run as root (`adb root`, check `id -u == 0`): needed for prefs and to start a possibly non-exported service. Exported status [UNVERIFIED]. adbd may revert to shell uid (2000) after restart.
- `am` equivalents need `--user 0`.
- app_process: no Context; hidden-API reflection breaks across Android versions. Pin the image.
- Exit code 0 from `am`/app_process does not mean sent. Parse a structured helper result.

### 3.6 Verifying success

Before sending record `w = MAX(_id)`. Then poll (bounded, e.g. 15-30 s):
`chat_logs WHERE _id > w AND chat_id = ? AND user_id = own_id`, decrypt, match text (text type 1) or type 2/27 for images.
- Success evidence: matching row with a server `id` [doc PR135 used "new row exists"].
- A local row may appear while upload is pending or failed; a pending table (such as `chat_sending_logs`) and failure state are **[UNVERIFIED]**.
- Three states: confirmed, failed (rejected before dispatch), unknown (dispatched, no row). Never auto-retry unknown.
- Record the matched `id` so the echo is not bridged back to Matrix. Two identical texts: consume rows in order, one per send.
- `client_message_id` cannot be set by the sender here.

## 4. Message types and media

### 4.1 Codes (`type & ~0x4000`) [mooo, node-kakao, Iris]

| Code | Meaning | Code | Meaning |
|---|---|---|---|
| 0 | feed/system | 20 | animated sticker |
| 1 | text | 21 | nudge |
| 2 | photo | 22 | spritecon / actioncon |
| 3 | video | 23 | search |
| 4 | contact | 24 | post |
| 5 | audio | 25 | animated sticker ex |
| 6 | animated emoticon | 26 | reply |
| 7 | gift | 27 | multi photo |
| 8 | digital item image | 28 | large video (mooo) |
| 9 | link | 29 | large file (mooo) |
| 10 | old location | 51 | VoIP |
| 11 | avatar | 52 | live talk |
| 12 | sticker | 71 | leverage (rich card) |
| 13 | schedule | 72 | alimtalk |
| 14 | vote | 73 | plus leverage |
| 15 | lottery | 81-83 | channel messages |
| 16 | location | 96-98 | open chat schedule/vote/post |
| 17 | profile | 100/101 | universal |
| 18 | file | | |

Iris's classifier labels some differently (12 contact, 16 long_app, 18 gif, 23 memo, 25 app, 26 app_feed, 27 list, 71 feed); prefer the table above [src two independent sources]. openkakao uses 14=gif, 12=audio, 26=file: protocol-send heuristics, ignore. Unknown codes: emit a notice, never drop.

Feed types: 1 invite (`inviter`, `members`), 2 leave (`member`, `kicked`), 4 open join (`members`), 6 kicked, 11/12 manager grant/revoke, 13 rewrite, 14 delete-for-all, 15 host handover, 18 team event, 25 edit.

### 4.2 Attachment JSON (decrypted)

| Type | Keys |
|---|---|
| 1 text | optional `mentions:[{user_id, at:[index], len}]`; link preview fields. Long text: `path`, `k`, `s`, `sd:true` (full text must be downloaded; URL form [UNVERIFIED]) |
| 2 photo | `url`, `k`, `s`, `w`, `h`, `mt` (may be `image/jpg`), `cs` (SHA-1), `thumbnailUrl`, `thumbnailWidth/Height`, `expire` (ms), `cmt` caption |
| 27 album | `imageUrls[]`, `thumbnailUrls[]`, `kl[]`, `wl[]`, `hl[]`, `sl[]`, `csl[]`, `mtl[]`, `thumbnailWidths[]`, `thumbnailHeights[]` |
| 3 video | `url`, `k`/`tk`, `w`, `h`, `d` duration, `s`, `cs`, `expire` (**seconds** per mooo) |
| 5 audio | `url`, `k`, `d`, `s`, `expire`. `d` unit: node-kakao says ms [UNVERIFIED] |
| 18 file | `name`, `s` and/or `size`, `url`, `k`, `cs`, `expire` (ms) |
| 6/12/20/22/25 emoticon | `path` (relative item path), `name`, `type`, `alt`, `sound`, `width`, `height` |
| 16 location | `lat`, `lng`, `a` address, `c`; node-kakao says scaled by 1e10, kakaotalk-bridge also accepts plain degrees or 1e6 |
| 4 contact | `name`, `url` (vcf) |
| 17 profile | `userId`, `nickName`, `fullProfileImageUrl`, `profileImageUrl`, `statusMessage` |
| 26 reply | see 1.6 |
| 71 leverage | images at `C.THL[].TH.THU` [src irispy-client] |

Validate every field; shapes come mostly from protocol (LOCO) observations. That local DB attachment JSON is identical is [inf], supported by Iris/irispy using `url`/`imageUrls`.

### 4.3 Download, encryption, expiry

- Use `url` / `imageUrls[i]`. HTTPS GET, no extra auth observed; mooo: downloaded file bytes matched the original and SHA-1 `cs` [doc, protocol client]. So ordinary-chat media is not file-level encrypted. Secret chat media/messages: [UNVERIFIED], assume unsupported.
- Fallback without `url`: `https://dn-m.talk.kakao.com/talkm/{k}` [src openkakao, UNVERIFIED whether still served].
- Hosts to allowlist [src kakaotalk-bridge]: `*.kakaocdn.net` (e.g. `talk.kakaocdn.net`), `dn-m.talk.kakao.com`, `dn.talk.kakao.com`, `mud-kage.kakao.com`. HTTPS only, re-check every redirect, refuse private IPs, cap size, verify `s` and `cs`.
- Expiry [doc kakaobridge]: URL query `expires` (unix s) about 3 days after the history read; attachment `expire` about 2 weeks. How the local DB's URLs refresh is [UNVERIFIED]. **Download at ingest time.** 401/403/404/410 = expired (final); 429/5xx retry. URLs and keys are secrets: do not log.
- Emoticon assets are stored encoded/not directly viewable [doc kakaobridge]; send a text fallback with `alt`.
- Files cached by the app may exist locally only after the app downloads them [UNVERIFIED].

## 5. Deployment

### 5.1 Host

Linux with binder: `apt install linux-modules-extra-$(uname -r)`; `modprobe binder_linux devices="binder,hwbinder,vndbinder"`; persist across boots. `ashmem_linux` on old kernels, else `androidboot.use_memfd=1`. On kernels using binderfs, bind-mount the binderfs nodes into `/dev/binder` etc. (kakaotalk-bridge's Lima override) [src]. Dedicated VM recommended: the container is `privileged`.

### 5.2 Image and compose [src kakaotalk-bridge compose]

- `redroid/redroid:14.0.0-latest@sha256:a3e654caad74faed03cd5ead057a989e06f507778cda678e5d3b9772e0092f1c`
- 64-bit-only hosts (some ARM, Apple Silicon VMs): `redroid/redroid:14.0.0_64only-latest@sha256:0a611199ba2e0b5d60af39b3327a517f6407231f4352114ed3bd3cbfe2be69aa`
- Digests not checked against the registry [UNVERIFIED]. Android 15/16 tags exist; untested with KakaoTalk.
- `privileged: true`; volume `android-data:/data`; ports `127.0.0.1:5555:5555`; own network; `mem_limit: 4g`, `pids_limit: 2048`; their `restart: "no"` (a supervisor restarts).
- Command args:
  `androidboot.redroid_width=1200`, `androidboot.redroid_height=1920`, `androidboot.redroid_dpi=240`, `androidboot.redroid_fps=15`, `androidboot.redroid_gpu_mode=guest`, `androidboot.use_memfd=1`, `ro.build.characteristics=tablet`, `ro.product.model=SM-T970`, `ro.product.brand=Samsung`, `ro.adb.secure=1`
- Iris's install script uses only the model and brand props with `14.0.0-latest` and publishes 5555 and 3000 on all interfaces. Do not copy that.
- x86_64 host: KakaoTalk's native ABIs must match; ARM translation may be needed [UNVERIFIED]. arm64 host is the safer choice [inf]. kakaotalk-bridge has not verified amd64 login.
- Locale: kakaotalk-bridge sets `persist.sys.locale=ko-KR` on a fresh device before installing.
- Tablet props and screen size **do not guarantee** the secondary-device option [doc].
- Share the data volume with the bridge container; mount read-only only if SQLite WAL reading works that way (likely needs rw for `-shm`) [UNVERIFIED]. rw access means a bridge bug can corrupt the app DB.

### 5.3 ADB exposure

- Never publish 5555 publicly; redroid docs warn of container and host compromise. Prefer no published port: bridge reaches `redroid:5555` on a private Docker network. If publishing, loopback only, access via SSH tunnel.
- `ro.adb.secure=1` plus pre-provisioned keys: `/data/misc/adb/adb_keys` (dir 1000:2000 mode 2750; file 1000:2000 mode 0640), written before Android starts. Key format is Android's RSA-2048 public key blob (what `adb keygen` writes in `.pub`). Whether this image enforces it should be tested with an unknown key.
- An authorised ADB client has root and the whole account. Protect the key like the account password.

### 5.4 Installing KakaoTalk

Package `com.kakao.talk`. redroid has no Google services.
1. Preferred [src `import-phone-apks.py`]: from the owner's phone with Play-installed KakaoTalk, `adb -d shell pm path com.kakao.talk`, pull **all** split APKs, `adb install-multiple` into redroid. Splits must match redroid ABI/density (a phone's ABI split may not suit x86_64).
2. kakaotalk-bridge's default: Aurora Store (F-Droid `com.aurora.store_76.apk`, SHA-256 pinned in their `device/setup.py`), anonymous login. Aurora is an unofficial Play client.
3. APK mirror sites: not official. Whether Kakao offers a direct official APK download: [UNVERIFIED].
Verify with `apksigner verify --print-certs`; kakaotalk-bridge pins signer SHA-256 `2b06cc3d47782d7c497c07f17cb5f859cd6bbcb66829f3e67b96b7a44820d2ce` (their value; cross-check against your phone's install).
Disable surprise upgrades (no store) and upgrade deliberately: 26.10 broke sending.

### 5.5 Viewing and login

- scrcpy: `adb connect host:5555` then `scrcpy -s host:5555`, over an SSH tunnel; needs an authorised key.
- ws-scrcpy: browser client; its README states no authorization at any level, no encryption by default, and the on-device server listens on all interfaces. Bind to loopback, run only during setup.
- Minimal alternative [src kakaotalk-bridge webui]: `adb exec-out screencap -p` plus `input tap/swipe/keyevent`. Korean text entry needs an IME (they ship one); scrcpy clipboard/text may suffice [UNVERIFIED].
- On the login screen choose **"다른 기기와 함께 사용"** (use with another device). If absent, or if it asks to move the primary device, stop: continuing can log out the phone. After login, decline chat restore (their guidance) and confirm the phone is still logged in.
- One mobile sub-device per account: approving a second replaces the first [doc kakaobridge, protocol level]. A real tablet would be kicked.
- Keep notifications enabled and keep the app out of chat screens, or the referer/notification path and read state are affected. Disable Android battery restrictions for the app [inf].

## 6. Must-verify on the real device before coding further

1. `PRAGMA table_info` for every table above on the installed version (26.10).
2. Own id source still present on 26.10.
3. Text send with `recipient_id` on redroid Android 14: DM, group, open chat.
4. Image send path on 26.10, screen idle.
5. Local DB effect of an edit and of both delete kinds.
6. Enc vectors pass; real rows decrypt.
7. Read-only WAL access from the bridge container under write load.
8. Whether sending or receiving changes read receipts.
