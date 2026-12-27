# Endpoints

What a BOOX tablet calls, what libreboox answers, and what it leaves alone. Every endpoint in the inventory is listed here or counted in a group; the full table is [`endpoints/inventory.tsv`](endpoints/inventory.tsv).

## What this is

- The tablet's vendor apps call Onyx's cloud ("BOOX cloud") and some third parties. libreboox answers the Onyx calls on the owner's server, refuses the ones it does not replace, and leaves the hosts built into the apps and the engines they call directly to the companion's filter on the tablet (or a firewall or DNS blocker of your own) ([block list](blocklist/libreboox-blocklist.txt)); third parties the owner chooses are left alone.
- Gathered by static analysis of the network interfaces in the vendor's system apps (firmware for the BOOX Go 10.3, Android 13): the Retrofit annotations in every dex file (HTTP method and path), plus host names from the apps' strings. Nothing ran on the network; this shows what the firmware *can* call. What the tablet really calls shows up in libreboox's request record (web app, **Requests**).
- Endpoint names only: interface names, HTTP methods, paths and method names. No vendor code is included.
- "Done" means libreboox's code answers it today. "Planned" means the design has it in a later phase; until then libreboox refuses it as listed. Phases are those of the design: 2 companion tablet settings and the block list, 3 AI endpoints, 3c cloud library from WebDAV directories, 5 research on engines the firmware calls directly.

## How to read it

- Paths are as written in the app, relative to the service's base URL. On the main API that base is `/api/1/` or `/api/v2/`; libreboox strips `/api/v2`, `/api/1` and `/api` before matching.
- The answers shown assume the call arrives below the main API, where the cluster entry sends Onyx's services. The same call on the shop or cloud-data host gets 404, recorded as refused.
- `GET` (URL at call time) means the app passes the whole URL when it calls (Retrofit `@Url`), so the path is not in the code.
- Answers of calls libreboox does not serve, all with nothing forwarded and no body read or stored:
  - **404, recorded as telemetry**: device data, statistics and logs. The record keeps the method and the rule, never the rest of the path (serials, MACs).
  - **404, recorded as refused**: services libreboox will not serve.
  - **501, recorded as unknown**: any other path below the main API.
  - **404, recorded as unknown**: any other path.
  - Recorded means one row per method and path template, with a count and first and last time. Identifier segments become `{id}`. No query, headers, body or client address.
- `inventory.tsv` columns: `interface` (the Retrofit interface, fully qualified), `http_method` (`HTTP` = a custom verb), `path` (empty = URL at call time), `java_method` (as decoded), `category` (this document's section, below).

## Hosts

Every vendor host in the firmware's strings, and the third parties its apps call directly. The cluster entry is the host table the companion installs on the tablet: it points every Onyx service at libreboox's own address, so the tablet never needs an Onyx host to reach libreboox. "The companion's filter" is the DNS filter in the companion on the tablet: it blocks the hosts on libreboox's block list and your own entries, once you turn it on (guide, Blocking BOOX hosts). Any firewall or DNS blocker you use instead does the same job; libreboox runs no DNS service itself.

The **Block list** column decides what is on libreboox's block list ([`blocklist/libreboox-blocklist.txt`](blocklist/libreboox-blocklist.txt), one host per line; [`blocklist/libreboox-hosts.txt`](blocklist/libreboox-hosts.txt), hosts-file format; both also served by libreboox at `/blocklist.txt` and `/blocklist-hosts.txt`). `yes`: every host named in the row is listed (IP addresses excepted: a DNS blocker cannot block them). `no`: not listed; the hosts the cluster entry sends to libreboox are among them, so the list stays minimal. The companion's filter uses the same list, plus your own entries, which are not in these files. A test (`crates/libreboox/tests/blocklist.rs`) regenerates both files from this table and fails when they differ.

| Host | For | libreboox | State | Block list |
|---|---|---|---|---|
| `data.boox.com`, `en-data.boox.com`, `eur.boox.com`, `en-lon.boox.com` | Main REST API (account, sync control, AI, telemetry); handwriting recognition (MyScript) licence check and activation | cluster entry → libreboox's base URL; routed by path. Except MyScript: the notes app calls `http://en-data.boox.com` (`data.boox.com` in China) directly, hard-coded and not through the cluster entry, only after the user turns handwriting recognition on and agrees. No BOOX account is involved; it sends the model and firmware fingerprint, and on activation the Wi-Fi MAC address and Android ID | done; MyScript accepted (the user's decision, owner 2026-12-14) | no: the cluster entry covers them; MyScript's call is the user's choice |
| `en-client.boox.com`, `eu-client.boox.com`, `client.send2boox.com`, `send2boox.com` | Content host, Send2Boox | cluster entry → libreboox's base URL | done | no: the cluster entry covers them |
| material host (cluster field only) | Template Hub page | cluster entry → `/templates/hub` | done | no: no host name of its own |
| `cb.boox.com`, `eurcb.boox.com`, `cb.send2boox.com` (`wss://…/neocloud`) | Couchbase replication (notes, reader data, messages) | cluster entry → `wss://<libreboox>/replicate`, tunnelled to Sync Gateway | done | no: the cluster entry covers them |
| `push.boox.com` | Shop | cluster entry → `/sink/shop`: 404, refused | done | no: the cluster entry covers it |
| `log.boox.com`, `en-log.boox.com` | Log and report upload | cluster entry → `/sink/log`: 204, body discarded unread, not recorded | done | no: the cluster entry covers them |
| cloud-data host (cluster field only) | Cloud-storage provider list, misc. | cluster entry → `/sink/data`: 404, refused, except the provider list | done | no: no host name of its own |
| `oss-*.aliyuncs.com` (note, backup, AI, log, test buckets) | Note blobs and other files | cluster entry: every OSS endpoint → libreboox's base URL, every bucket → libreboox's own | done | no: shared by every Aliyun customer (never block all of `aliyuncs.com`) |
| `onyx-static.oss-cn-shenzhen.aliyuncs.com` | Static files (cloud fonts) | not in the cluster entry; the companion's filter (or your own blocker; exact host) | blocked | yes |
| `index1`–`index5.boox.com`, `index1`–`index5.send2boox.com` | Server discovery (`serverInfos`) | built into the apps; the companion's filter (or your own blocker) | blocked | yes |
| `ntp1.boox.com`, `ntp2.boox.com` | Time server (Android setting `ntp_server`) | not replaced: the BOOX launcher writes `ntp1.boox.com` into `ntp_server` whenever Wi-Fi connects. BOOX sees the tablet's IP address and when it goes online | accepted (owner, 2026-12-14) | no: accepted |
| `en-ntp.boox.com/generate_204` (BOOX's setting `captive_portal_http_url_config`, with Google's addresses below); defaults when it is missing: `en-rom.boox.com`, `boox.com` (Chinese locale) | Connectivity check on every network connect | not replaced: the BOOX launcher writes the setting back on every start, and BOOX's NetworkStack reads only it (not Android's `captive_portal_*_url`). BOOX sees the tablet's IP address and when it goes online | accepted (owner, 2026-12-14) | no: accepted |
| `eu-ntp.boox.com`, `ntp.send2boox.com`, `connectivitycheck.platform.hicloud.com` (Huawei), `connect.rom.miui.com` (Xiaomi); also BOOX's own check address (accepted, row above) and Google's below | The BOOX launcher's own connectivity check | built into the launcher, not configurable; the companion's filter (or your own blocker). Blocking is harmless: a failed check counts as no login page | not replaceable | yes |
| `connectivitycheck.gstatic.com`, `www.google.com`, `play.googleapis.com`, `clients1.google.com`, `clients3.google.com` | Google's connectivity-check addresses in BOOX's stock setting and in the launcher | unchanged | not replaced (Google) | no: Google is out of scope (owner, 2026-12-14) |
| `test.boox.com`, `dev.send2boox.com`, `cb-dev.send2boox.com`, `oa.o-in.me`, `cloud.o-in.me`, `59.41.197.202`, `119.23.143.188` | Onyx development, test and factory servers | not used by release builds as far as the strings show; the companion's filter (or your own blocker). The two IP addresses need no lookup, so no DNS filter can block them | blocked (names only) | yes |
| `openspeech.bytedance.com`, `openspeech.byteoversea.com`, `snssdk.com`, `ic.snssdk.com`, `effect.snssdk.com`, `api.huoshan.com`, `api.hypstar.com`, `httpdns.volcengineapi.com` | ByteDance speech SDK (TTS; dictation only without libreboox's `asr` document) and its network stack | never reaches libreboox; the companion's filter (or your own blocker; `snssdk.com`: the SDK builds names under it) | not replaceable | yes |
| `vop.baidu.com`, `vse.baidu.com`, `yuyin.baidu.com`, `audiotest.baidu.com`, `httpsdns.baidu.com`, `httpdns.baidubce.com` | Baidu speech recognition SDK, its usage statistics and HTTP-DNS (sync app) | never reaches libreboox; the companion's filter (or your own blocker) | not replaceable | yes |
| `tsn.baidu.com`, `tts.baidu.com`, `upl.baidu.com` | Baidu text-to-speech and its statistics | never reaches libreboox; the companion's filter (or your own blocker) | not replaceable | yes |
| `aip.baidubce.com`, `api.fanyi.baidu.com` | Baidu OCR, Baidu translation | never reaches libreboox; the companion's filter (or your own blocker) | not replaceable | yes |
| Google Vision and Translate, Microsoft Translator (`api.cognitive.microsofttranslator.com`), Tencent (`api.ai.qq.com`) | OCR and translation engines, called only when chosen in an app | never reaches libreboox | not replaceable | no: general-purpose hosts, called only when chosen; add them yourself if wanted |
| `open.weixin.qq.com` and WeChat's API | WeChat login, share, transfer | never reaches libreboox; only on user action | not replaceable | no: only on user action |
| Cloud-storage and calendar providers (OneDrive, Google Drive, Dropbox, Notion, OneNote, Readwise, Zotero, Evernote, Youdao Note, Baidu Pan, Aliyun Drive, Outlook, Google Calendar) | Only after the owner signs in in that app | never reaches libreboox; untouched | not replaced (owner's choice) | no: the owner's choice |
| Book-store operators (JD, YueWen, ZhiShu, iGet), Bugly and iFlytek (iGet shop app only) | Stores | never reaches libreboox; the shop app is disabled by setup | not replaceable | no: the shop app is disabled |

Blocking the listed hosts is safe for libreboox: the tablet reaches libreboox only at its own address (the companion refuses any Onyx host as libreboox's address or in the cluster entry), and libreboox itself calls no Onyx host. Never block your libreboox host. Before you return the tablet to stock (companion, **Unenroll**) or update its firmware on stock, switch the blocking off: stock BOOX needs these hosts.

## Protocol endpoints outside the inventory

These are not Retrofit interfaces, so they are not rows of `inventory.tsv`. All done.

| Endpoint | Method | libreboox answers |
|---|---|---|
| `/replicate/_blipsync` | GET (WebSocket) | Checks the `SyncGatewaySession` cookie against its own grants, then joins the connection to Sync Gateway on loopback byte for byte. Closes it when the grant expires or the device is removed (Devices, **Remove**, or **Unenroll** in the companion). |
| `/<uid>/…`, `/<bucket>/…`, any request signed `Authorization: OSS …` | PUT, GET, HEAD, DELETE, bucket listing | OSS-compatible blob store (note pages, shapes, points, resources, PB models). Files under the data directory. Credentials from `config/stss`. |
| `/sink/log/…` | any | 204, body discarded unread, not recorded. |
| `/templates/hub` | GET, HEAD | The Template Hub page: the owner's templates, each a button that hands the template to the notes app (`native.downloadLibrary`). One same-origin script. |
| `/templates/files/<name>` | GET, HEAD | A template file, by the name the hub lists. |
| `/s/<token>` | GET, HEAD | A file shared by QR code from the reader, to anyone with the link, for 24 hours. Pictures and text are shown, anything else is downloaded. Then 404, and the file is deleted. |
| `/api/v1/companion/enroll`, `endpoints`, `revoke`, `reference`, `probe`, `notes` | POST, GET, POST, GET, POST, POST | The companion's API: enrollment with a one-time code (handed out by USB setup only), the cluster entry, revoke (Unenroll); the notebook count (numbers only); the hosts and the Private DNS settings to measure, and the measurement (cleaned rather than refused: what was not asked for is dropped, texts are trimmed; stored per device, answered with each row judged: each row carries `id`, `label` and `how`, its lines `state`, `group`, `item`, `via`, `expected`, `result` and `text`. Groups: `problem`, `blocked`, `libreboox` (a cluster field pointing at libreboox, a host the cluster entry replaces (the companion shows one entry per row, by `label`, with the hosts it replaces), or a host whose DNS answers libreboox's address), `custom` (your own entries, blocked or answered by libreboox), `not_filtered` (accepted) and `info`. A host line in `not_filtered` also carries `why`, a short plain-language reason it is accepted (the row's, or for `data.boox.com` and `en-data.boox.com`, which handwriting recognition calls directly, that reason; the companion shows each reason once with its hosts); `crates/libreboox/src/reference.rs`, which repeats the Hosts table above, a test keeping its listed hosts equal to the block list). |
| `/api/v1/companion/notes` | POST | The companion's count of notebooks and folders in the notes app (`{"notebooks", "folders", "measuredAt"}`, numbers only; `null` when the notes app could not be read); 204. The latest per device is shown on the Integrations overview beside the notebooks Sync Gateway holds (`crates/libreboox/src/notes.rs`). |
| `/api/v1/setup/…` | GET, POST | The USB setup runners' API (owner session or setup code). |

## Replaced by libreboox

### Account and sign-in

One local account; its credentials reach the tablet at enrollment. Every answer needs the device's bearer token unless noted.

| Endpoint | Method | libreboox answers | Phase |
|---|---|---|---|
| `users/signin` | POST | Checks account and code; issues a bearer token valid 180 days. | done |
| `users/checkRegistrationStatus` | POST | `isRegistered: true` for the enrolled account. | done |
| `users/me` (three interfaces: `CloudAccountService`, `data.v2.ContentService`, `android.service.ContentService`) | GET | The local account: uid, name `libreboox`, empty `parent`, storage limit. | done |
| `token/refresh` | GET | Extends the same token; never 401 for a live device. | done |
| `users/device` | POST | Empty success. | done |
| `devices/logout` | POST | Empty success. | done |
| `statistics/user/left` | GET | Storage left: the full limit. | done |
| `statistics/v2/user/storage` | GET | Bytes stored per area (notes, reader, calendar) and what is left. | done |
| `service/core/feature` | GET | Fixed feature list (the launcher's SIM check); no token needed. | done |

### Usage limits

These need the device's bearer token.

| Endpoint | Method | libreboox answers | Phase |
|---|---|---|---|
| `userPowers/useinfo` | POST | Every asked feature enabled, limit 999 999, nothing used. The translate service's tag `FY` answers with target `feishuFY`, the ONYX engine's quota key (without it the tablet never sends a translation). | done |
| `userPowers/updateUseinfo` | POST | Same, for one feature. | done |
| `userPowers/uselimit` | POST | Same, per listed target. | done |

### Cloud sync (notes, reader data, calendar memos)

Notes, reader data and calendar memos are sync documents in Couchbase replication (`/replicate`, above) plus blobs in the OSS store. They have no endpoint of their own.

| Endpoint | Method | libreboox answers | Phase |
|---|---|---|---|
| `users/syncToken` | GET | A Sync Gateway session for the device (the tablet sees only a front id; the backend session stays on the server). | done |
| `users/updateSyncChannels` | POST | Records the channels the device subscribes to. | done |
| `notes/version` | POST | Success if the note-tree blob it names is stored, else 404. | done |
| `config/stss` | GET | Short-lived OSS credentials for libreboox's own store. | done |

### Library and cloud storage

| Endpoint | Method | libreboox answers | Phase |
|---|---|---|---|
| `certificates/findByNameWithKey` (cloud-data host, `name=cloudStorageV2` or `cloudStorage`) | GET | An empty provider list, encrypted as the app expects. The Library then uses its built-in providers, so WebDAV works. Other names: 404, refused. | done |
| Books in the BOOX cloud library: uploads, the tablet's own uploads, WebDAV folders | – | No new tablet endpoint: the tablet reads what libreboox already serves. For a book uploaded in the web app or found in the owner's WebDAV folders (read only: PROPFIND and GET), libreboox writes three Sync Gateway documents: the metadata record (`<uid>#<bookId>`, channel `<uid>-READER_LIBRARY`), its commit, and a `msgType` 6 message (`<uid>-MESSAGE`); the file goes to libreboox's own OSS store. Books the tablet uploads itself are listed from the `<uid>-READER_LIBRARY` changes feed (records whose file is in libreboox's store). Delete writes the removal documents (metadata `status` 1 with `librebooxRemoved`, commit, MESSAGE); a record the tablet set to `status` ≠ 0 is in the tablet's trash (kept, listed as such, back at `status` 0 after a restore); a record the tablet deleted deletes the book on libreboox and gets nothing written. Nothing is written to WebDAV. Guide section 14. | done, tablet: pending |

### Sharing by QR code

| Endpoint | Method | libreboox answers | Phase |
|---|---|---|---|
| `url` (NeoReader: a screenshot, or a PDF exported from Markdown) | POST | A link (`/s/<token>`, above) to the file the reader has just put into the OSS store under `<uid>/share/`. The reader shows it as a QR code. With a bitvault set: the address of an unlisted paste there with the file, for 24 hours; 502 when it takes none. | done, tablet: pending |

### Files sent to the tablet

| Endpoint | Method | libreboox answers | Phase |
|---|---|---|---|
| `push/message?where=` (BooxDrop's search) | GET | `{count, list}` without an envelope: the files sent from the web app whose name contains `title`, newest first, by `limit` and `offset`. | done, tablet: pending |
| `push/message/batchDelete` (BooxDrop's delete) | POST | Deletes the files and messages named in `ids`; an unknown id is ignored. | done, tablet: pending |

BooxDrop's own list and its automatic download need no endpoint: each file is a synced message document (`<uid>-MESSAGE`, `msgType` 2, `contentType` `digital_content`). The download is a presigned GET on the OSS store (query `OSSAccessKeyId`, `Expires`, `Signature`, `security-token`). BooxDrop's remote access, an unencrypted WebSocket at `/share/<uid>` on port 80, is not served (owner decision 2026-12-27).

### Note templates

| Endpoint | Method | libreboox answers | Phase |
|---|---|---|---|
| `resource/layout` (below `/api/v2/boox/`) | GET | Version 1; no token needed. | done |
| `resource/batchUpdate` (below `/api/v2/boox/`) | POST | An empty item list, so the notes app neither updates nor deletes templates. | done |
| Template Hub, template files | GET | See protocol endpoints above. | done |

### AI

All AI in the apps goes through one app (ksync) to the main API. libreboox serves it on the owner's OpenAI-compatible endpoint, with the model per feature set in the web app (guide, section 13). Every call needs the device's bearer token unless noted.

| Feature | Endpoints | Today | Phase |
|---|---|---|---|
| Chat stream | `POST service/sendMessageWithStream` (not a Retrofit row) | The answer as a stream of lines from the chat model, or the tablet model picked; a keepalive line every 20 s. Saved in the conversation. | done, tablet: pending |
| Reading assistant | `POST service/ai/reading` | `init`: the reading prompt for the book. Otherwise a stream from the chat model (images model for a picture), then up to 3 follow-up questions. | done, tablet: pending |
| Translation (Volcengine-shaped; shown as ONYX on the tablet) | `POST service/translate`, `POST service/translateViaStream` (not a Retrofit row) | The translation of each text (at most 50), in Volcengine's shape; the stream grows line by line. The `translate` document in Sync Gateway makes ONYX the only engine the tablet offers. | done, tablet: pending |
| Conversations | `DELETE service/ai/conversation/{conversationId}/record/{id}`, `DELETE service/ai/conversation`, `DELETE service/ai/conversation/{id}`, `GET service/ai/conversation`, `GET service/ai/conversation/{id}/record`, `POST service/ai/conversation`, `POST service/ai/conversation/{id}/interrupt`, `PUT service/ai/conversation/{id}` | Stored on libreboox until deleted on the tablet; newest first, paged. Interrupt stops the running answer. | done, tablet: pending |
| Conversation id | `GET users/anonymousId` | The account's uid. | done, tablet: pending |
| Model and prompt lists | `GET ai/prompt/list`, `GET service/ai/modelConfig` | The owner's prompts for the asked scene; the owner's tablet models, the default marked (one model `libreboox` when none). Neither needs a token (the tablet sends none). | done, tablet: pending |
| Book summary | `GET bookparse/log`, `GET bookparse/query`, `GET bookparse/record/{id}`, `GET bookparse/usageInfo`, `POST bookparse/activate`, `POST bookparse/async`, `POST /compatible-mode/v1/files` | Upload (EPUB, PDF, TXT; with the files key from the `aliyunAI` document, no bearer), a summary job, its result (summary, key points, chapters, follow-up questions), an unlimited quota, the job list. | done, tablet: not reachable (the apps offer it only in the China cluster; AI checklist) |
| Meeting minutes | `GET service/ai/meetings/options`, `GET service/ai/meetings/queryMinutes`, `POST service/ai/meetings/minutes` | Three options (Summary, To-dos, Decisions); a job that reads the handwritten pages with the minutes model; its Markdown result. | done, tablet: not reached (behind the launcher's Beta features; AI checklist) |
| Transcription of recordings | `GET service/asr/languages`, `POST service/asr/createTask`, `POST service/asr/getTask` | The languages (Dictation, below); a job for a recording in libreboox's store; its state and result link. Without a recording (live meeting transcription): "Live transcription is not available." | done, tablet: not reachable (the apps offer it only in the China cluster; AI checklist) |
| Transcription result | `GET` (URL at call time) | libreboox hands out `/api/1/service/asr/result/<id>`: the timed paragraphs, no token, 7 days. | done, tablet: not reachable (the apps offer it only in the China cluster; AI checklist) |

Not set up (no endpoint, or the feature's model empty): chat, reading, translation, minutes, `bookparse/async` and `createTask` answer code `100004`, "AI is not set up in libreboox."; the other calls answer as before (404 or 501, recorded); conversations and `anonymousId` are always served. A failing endpoint gives code `100008` with "The AI endpoint did not answer.", "The AI endpoint refused the request." (key, request or redirect refused), or "The AI endpoint is rate-limiting; try again later." (HTTP 429); a failure inside libreboox (its store or settings) code `-1`, "libreboox could not answer." Minutes, book summaries and transcriptions are jobs that run one at a time (the web app's AI page lists them). A failed job's poll carries the job's reason: `queryMinutes` and `getTask` in the answer's `message` (their beans have no field for it), `bookparse/query` in `errorMessage` and `message`, with an error code that follows why it failed (`100004`, `100008` or `-1`).

The research these rest on is static. "tablet: pending" stays until [the tablet checklist](qualification/phase3-ai-checklist.md) confirms the shapes.

### Page OCR

| What | Endpoints | Today |
|---|---|---|
| Online OCR in the reader (Volcengine-shaped, via the main API) | `POST service/ocr`, `POST service/ocr/file` | done (tablet: pending): Tesseract on this server, in the languages the owner ticked. The `pageOcr` document in Sync Gateway makes the tablet choose this engine. No language ticked: code `100004`, "OCR is not set up in libreboox."; a page that cannot be read: `-1`, "libreboox could not read the page." |

### Dictation

The microphone key of the BOOX keyboard. The sync app's speech service has several engines and uses the one the synced `asr` document names; that document also gives the engine's address. libreboox names Alibaba's engine (`aliyunNLP`), whose protocol is public, with an address on itself. Alibaba is never contacted. Built from the vendor code and the protocol's documentation; the engine is a native library that is not in the app's APK, so it is unconfirmed until it has run on a tablet.

| What | Endpoints | Today |
|---|---|---|
| Speech connection | `GET /replicate/speech/<key>` (WebSocket) | done (tablet: pending): 16-bit PCM in, text back while speaking. The speech is split at the pauses and each piece goes to the transcription model. Wrong key: 403; no transcription model: 404. |
| Token and languages | `GET service/asr/token`, `GET service/asr/languages` | done (tablet: pending): a constant (the key is in the address; the app asks without signing in), and 23 languages plus automatic. |
| Usage of the speech engine | `POST statistics/usageRecord/save` | 404, recorded as telemetry |
| Languages of the ByteDance engine | `GET service/volc/speech/LanguageSupport` | 404, recorded as refused; that engine is not used |

Not available: live transcription in the notes app (recorder, meetings). The app shows it only for cluster language `zh`. Online text-to-speech: its address is built into the app.

### Areas with no replacement

Send2Boox, backup, updates, dictionaries, fonts, stores, holidays and RSS have no replacement in libreboox, done or planned. They are in the two sections below.

## Not replaced: blocked

Onyx's own services that libreboox refuses. The call reaches libreboox (the cluster entry points every Onyx host there) and gets the answer shown; nothing goes on to Onyx. Hosts built into the apps instead are cut off by the companion's filter or your own blocker (Hosts, above).

| Area | Interface | Endpoints | libreboox answers | Effect on the tablet |
|---|---|---|---|---|
| Account extras | `CloudAccountService` | `GET auth/qrcode/check`, `GET cloud/docs/test/userFlush`, `GET eink/passport/wechat/bind`, `GET passport/wechat/bind`, `GET token`, `GET users/checkPhoneOrEmail`, `GET users/v2/me/calibration/size`, `POST auth/qrcode/create`, `POST devices/action/state`, `POST eink/users/updatePhoneOrEmail`, `POST users/add/child`, `POST users/avatar`, `POST users/checkCode`, `POST users/child/login`, `POST users/del/child`, `POST users/destroy/account`, `POST users/ref/profile`, `POST users/sendVerifyCode`, `POST users/signupByPhoneOrEmail`, `POST users/signup`, `POST users/unbindAssociatedAccount`, `POST users/updatePhoneOrEmail`, `PUT devices/lock/state`, `PUT users/child/{id}/info`, `PUT users/updateInfo` | 501, recorded as unknown | Sign-up, verification codes, QR login, WeChat binding, child accounts, profile edits, account deletion, device lock and the OAuth `token` call fail. Not needed: the account is issued at enrollment. |
| Anti-theft | `CloudAccountService`, `DeviceProtectService` | `GET devices/reset/password`, `GET devices/canReset`, `GET devices/resetPass`, `POST devices` | 404, recorded as telemetry | No cloud anti-theft lock or reset password. |
| Shared notebooks, other sync extras | `OnyxSyncService` | `GET filedatas/getReviewData`, `GET noteGroups/common/config`, `GET noteGroups/list/all`, `GET noteGroups`, `POST filedatas/uploadFileData`, `POST noteGroups/addUserToGroup`, `POST noteGroups/aliyun/sts`, `POST noteGroups/apply`, `POST noteGroups/approve`, `POST noteGroups`, `POST noteGroups/feedback`, `POST noteGroups/reject`, `POST noteGroups/removeGroup`, `POST noteGroups/removeUserFromGroup`, `POST noteGroups/share/url`, `POST users/checkSyncUser`, `PUT noteGroups/{id}` | 501, recorded as unknown | Shared and group notebooks are unavailable. |
| Legacy templates | `OnyxTemplateService`, `DataRepositoryService` | `GET api/1/writeTemplates`, `GET user/template/{id}/attachment` below `/api/v2/boox/` | 501, recorded as unknown | The picker's cloud background tabs stay empty. The Template Hub replaces them; `batchUpdate` returns no items, so attachments are never asked for. |
| Reading statistics | `OnyxStatisticsService`, `SpeechCloudService` | `GET /api/1/statistics/annotationByDocId`, `GET /api/1/statistics/annotationByMd5`, `GET statistics/annotationList`, `GET statistics/person/{mac}`, `GET statistics/readDistribute`, `GET statistics/readingInfo`, `GET statistics/readTimeInfo`, `GET statistics/searchNote`, `POST /api/1/statistics/hideRecordByDocId`, `POST /api/1/statistics/hideRecord`, `POST /api/1/statistics/update`, `POST configUsers`, `POST statistics/`, `POST statistics/usageRecord/save` | 404, recorded as telemetry | Not sent with libreboox: both apps send these only when the cluster's region is `CN` (`ClusterInfo.isChineseCluster`, checked in `PushStatisticsRequest.checkPushable`, `ClearCloudStatisticsRequest` and `BaseStatisticsAction.isLoadCloudData`), and libreboox's region is `self-hosted`. The statistics screens show the tablet's local data; the auto-sync switch is hidden. Reporting `CN` would also move OCR, word lookup, index servers, handwriting resources, translation and fonts to Chinese services, so libreboox does not (owner decision 2026-12-14: reading statistics out of scope; [research](research/2026-12-14-reading-statistics.md)). `usageRecord/save` is speech-recognition quota accounting, not reading statistics. |
| Logs and crash reports | `OnyxLogService` | `GET encrypt/key`, `POST reports` | 404, recorded as telemetry | Nothing is uploaded. (On the log host, see Hosts: 204.) |
| Device identity and activation (serial, IMEI, MAC) | `OnyxDeviceCertsService`, `OnyxDeviceInfoService`, `ActiveDeviceAction$DeviceService`, `DeviceService`, `OnyxAPIService`, `data.v2.ContentService` | `GET api/DeviceCerts/cert`, `GET api/devicessn/getByCpu`, `POST api/1/device/detail/activate`, `GET devices/getSN`, `POST devices/updateIMEI`, `GET devices/getSN` (×2), `GET devices/findByMac`, `GET users/findByDeviceMac`, `POST devices/updateInstallationIdByMac`, `POST users/createByDevice` | 404, recorded as telemetry | Nothing identifying leaves the tablet. |
| Terms, privacy, feature flags | `OnyxStatementUpdateCheckService`, `data.v2.ContentService`, `OnyxOTAService` | `GET updateLogs/agreement/updatedAt`, `GET updateLogs/privacy/updatedAt`, `GET service/noteLab/features`, `GET updateLogs/html/title`, `GET deviceconfigs/query` | 404, recorded as telemetry | Terms and privacy update checks and the lab-feature list get nothing. |
| Help, FAQ, manual | `FeedbackService`, `UserManualService` | `GET faqs/category/list`, `GET faqs`, `GET faqs/{id}`, `GET cloudFiles/download/list` | 404, recorded as telemetry | Help, FAQ and the online manual do not load. |
| Feedback | `AIAssistantService` | `POST feedbacks` | 404, recorded as refused | Feedback cannot be sent. |
| Push, Send2Boox, share | `OnyxPushService`, `OnyxShareService` | `DELETE push/message/{id}`, `GET push/broadcast`, `POST push`, `POST push/saveAndPush`, `GET filedatas/shareFileData`, `GET users` | 404, recorded as refused (`users`: 501, recorded as unknown) | Send2Boox's own site, sending from the tablet and sharing notes by link do not work. Files are sent from libreboox's web app instead (above). |
| Device messages | `CloudAccountService`, `data.v2.ContentService` | see account extras (`devices/action/state`); `GET messages/type/notification`, `POST messages/setMessagesAsReaded` | 501, recorded as unknown | No BOOX notifications. |
| Cloud backup, export to the Onyx cloud | `OnyxBackupService`, `OnyxNoteService` | `DELETE appDatas/{appDataID}/{dataFileID}`, `GET appDatas/findBackupDatas`, `POST appDatas/add`, `POST appDatas/uploadData`, `POST /api/1/AppDatas/newUploadNote` | 404, recorded as refused | No BOOX cloud backup. Notes are kept by sync instead. |
| App store, shared app settings | `OnyxOTAService`, `EACCloudService` | `GET apks/getByPkg`, `GET apks`, `GET apks/{id}`, `GET apks/search`, `GET apks/touchDownloadCount`, `GET categories/app`, `POST apks/batchQuery`, `DELETE appConf/{id}`, `GET appConf/checkVersion`, `GET appConf/getConfByCode`, `GET appConf/my`, `GET appConf/query`, `GET appConf/recommended`, `GET AppConfs/checkVersion`, `GET AppConfs/getConfByCode`, `GET AppConfs/query`, `GET appConf/tags`, `POST appConf/{id}/download`, `POST appConf` | 404, recorded as refused | The app store is disabled by setup. F-Droid or Obtainium instead. |
| Education: groups, classes, homework, school libraries | `OnyxGroupService`, `OnyxHomeworkService`, `OnyxMeetingService`, `data.v2.ContentService` | `DELETE group/{groupId}/member/{accountId}`, `DELETE group/{id}`, `GET group`, `GET group/{groupId}/member`, `GET group/{id}`, `POST group`, `POST group/{groupId}/member`, `PUT group/{groupId}/member/{accountId}`, `PUT group/{id}`, `GET homeworks/{id}`, `POST homeworks/{id}/anwser`, `GET im/deleteRundomGroup`, `GET im/getRundomGroup`, `GET adusers/findByMac`, `GET books/{id}`, `GET courses/my`, `GET groups/{id}`, `GET groups/{id}/groupusers`, `GET groups/me`, `GET groups/myGroupsWithLibrary`, `GET groups/recursive`, `GET librarys/books`, `GET librarys/{id}/books`, `GET librarys/{id}/library`, `GET librarys/my`, `POST adusers`, `POST groups/{id}/createUserByDevices` | 404, recorded as refused | Unavailable; unused outside schools. |
| School and index servers | `OnyxIndexService`, `data.v2.ContentService` | `GET serverInfos`, `GET serverInfos/ssl`, `GET adapplys/phoneVerify`, `HTTP users/{id}/leaveGroups`, `POST apps/googleplay/check`, `POST auth/local`, `POST servers/bindServer`, `PUT users/{id}/bindDevice`, `PUT users/{id}/unbindDevice` | 501, recorded as unknown | None in normal use. The cluster comes from the companion. |
| WeChat | `OnyxAPIService`, `MeetingMinutesService` | `GET iotProducts`, `GET wechatIotMsg`, `GET wechatIot/one`, `GET wechatIot/pass/key`, `POST wechatIotMsg/del`, `POST wechatIot`, `POST wechatIot/reset`, `GET service/ai/meetings/pushStatus`, `GET weixin/server/pushStatus`, `GET weixin/server/qrcode/status`, `POST service/ai/meetings/push`, `POST weixin/server/qrcode/create`, `GET users/config`, `PUT users/config/meetingPush` | 404, recorded as refused (`users/config…`: 501, recorded as unknown) | WeChat transfer and sending minutes to WeChat do not work. |
| Mail through BOOX | `OnyxMailService` | `GET certificates/findByName`, `POST users/send/mail` | 501, recorded as unknown | Mail sign-in that needs BOOX-provided OAuth details, and sending through BOOX, fail. Mail accounts set up with IMAP and SMTP are not affected. |
| Calendar holidays | `OnyxCalendarService` | `GET calendar/holiday/data` | 501, recorded as unknown | No holiday markers. Events in CalDAV accounts set up in the calendar app are not affected. |
| RSS and saved web pages | `SubscriptionService` | `DELETE favs/{id}`, `GET favs`, `GET rsses/one/detail`, `GET subscribe/index`, `GET subscribe/list`, `GET subscribe/public/list`, `GET urlParses`, `GET webpage/folder/tree`, `GET webpage/list`, `POST favs`, `POST favs/device/del`, `POST rsses/get/readRecord`, `POST rsses/opml/import`, `POST rsses/set/readRecord`, `POST subscribe/folder`, `POST subscribe/rename`, `POST subscribe/sub`, `POST subscribe/unSub`, `POST subscribe/url`, `POST webpage/bat/del`, `POST webpage/bat/device/del`, `POST webpage/file/device/move`, `POST webpage/file/move`, `POST webpage/rename` | 501, recorded as unknown | The mail app's BOOX-hosted RSS reader and web-page folders are unavailable. |
| Factory provisioning and tests | `android.service.ContentService`, `OnyxProductionTestService`, `OnyxHardwareService` | `GET keybox/key`, `POST auth/local`, `POST devices/generateSNAndMAC`, `POST devices/generateSN`, `GET api/productionTest/query`, `POST api/productionTest`, `GET bl` | 501, recorded as unknown (`api/productionTest…`: 404, recorded as unknown) | None; factory use only. |
| Other | `OnyxConsumerService`, `OnyxWebQueryThirdSiteService`, `OnyxFileDownloadService`, `data.v2.ContentService` | `GET consumer`, `GET consumer/{id}`, `GET thirdsite`, `GET` (URL at call time), `GET` (URL at call time) | 501, recorded as unknown; the two call-time URLs: no URL is handed out | None known. |

## Not replaced: cannot or will not change

Functions that stay with Onyx or a third party. libreboox cannot stand in for them, or the owner chose not to. For each: why, and what the owner can do.

### Onyx content and updates

These reach libreboox (cluster entry) and get the answer shown. The function itself needs Onyx.

| What | Endpoints | libreboox answers | Why it can't be replaced | Owner's options |
|---|---|---|---|---|
| Firmware updates (OTA, touch-panel firmware, beta groups) | `GET firmware/update` (×2), `POST betaGroups/applyBeta`, `POST betaGroups/cancelBeta`, `POST betaGroups/queryBeta`, `POST firmware/downloadFirmware`, `POST TpFirmwares/getUpdate` | 404, recorded as refused | Firmware images are built and signed by Onyx; only Onyx can provide them. | Update deliberately: in the companion, **Unenroll** (stock settings back), update on stock, set up again (guide section 11). |
| BOOX system app updates outside firmware | `GET app/batchUpdate`, `GET app`, `GET app/list`, `GET appVersions/android/version` | 404, recorded as refused (`appVersions/…`: 501, recorded as unknown) | The apps are signed by Onyx. | As firmware updates. |
| Handwriting recognition licence and models (MyScript) | `GET /api/myscripts`, `POST /api/myScriptActives`, `POST /api/myScriptModels/check` | 404, recorded as refused, should one arrive; the notes app sends the licence check and activation to `http://en-data.boox.com` directly (Hosts) | A licence for a commercial engine, issued through Onyx; libreboox cannot issue one. Recognition itself runs on the tablet. | Accepted (owner, 2026-12-14): turning recognition on is the user's decision, and it needs no BOOX account. |
| Dictionaries, keyboard dictionaries, word lists | `GET api/dictionary/query`, `GET dictionary/{id}`, `GET dictionary/{id}/{format}/data`, `GET dictionary/{id}/{type}/cover`, `GET dictionary/list`, `GET api/dictionary/online/query`, `GET api/{version}/dictionaries`, `GET api/{version}/dictionary/{guid}`, `GET api/{version}/keyboard`, `GET api/1/stardicts/devices/cateItemList`, `GET api/1/stardicts/devices/cateList` | 404, recorded as refused | Onyx's licensed content. Serving own dictionaries is a later wish, not planned. | Download wanted dictionaries on stock first. Local dictionary files work without a server. |
| Cloud fonts | `GET fonts` | 404, recorded as refused | Onyx's licensed content (files on Onyx's static host, on the block list). | Download on stock first, or copy font files to the tablet. |
| Screensavers, mottos, poems | `GET api/1/mottos/devices/cateItemList`, `GET api/1/mottos/devices/cateList`, `GET api/1/poetries/devices/cateItemList`, `GET api/1/poetries/devices/cateList`, `GET api/1/screenSavers`, `GET api/1/screenSavers/old/list` | 404, recorded as refused | Onyx's content. | Local screensavers work. |

### Engines and SDKs that call third parties directly

These never reach libreboox.

| What | Interface | Endpoints | Why it can't be changed | Owner's options |
|---|---|---|---|---|
| ByteDance speech (live dictation, text-to-speech) and its network stack | `SpeechNetworkAPI`, `INetworkApi` | 12 calls, all with the URL set at call time | A closed SDK inside Onyx-signed apps; its hosts and protocol are its own. Dictation no longer needs it (Dictation, above); text-to-speech has its address built in and cannot be redirected. | Block `openspeech.bytedance.com` (on the block list); cloud TTS stops. Use Android's system TTS. |
| OCR engines | `BaiduOCRService`, `GoogleOCRService`, `TencentOCRService` | `GET oauth/2.0/token`, `POST rest/2.0/ocr/v1/accurate`, `POST images\:annotate`, `POST ocr_generalocr` | Hosts are fixed in the apps, not taken from the cluster entry. | Baidu: on the block list. Google and Tencent are not on it; leave them unselected or add their hosts as your own entries. |
| Translation engines | `translate.baidu.BaiduService`, `BingService`, `translate.google.GoogleService` | `POST translate`, `POST translate`, `POST v2` | As OCR. | As OCR (Baidu blocked; Bing and Google not on the list). Or pick the provider shown as ONYX (Volcengine in the code): it goes through libreboox (AI, above). |
| WeChat API | `WeChatAPIService` | `GET cgi-bin/token`, `POST ilink/api/cloud_register_device`, `POST ilink/api/mmiot/get_device_qrcode` | Tencent's service; only on user action. | Don't use WeChat transfer, or block WeChat's hosts in your own entries or blocker. |

### Book stores

Purchases, store accounts and the books' licences belong to the store operators; libreboox cannot sell or deliver them. The shop app (`com.onyx.igetshop`, which also carries the Bugly and iFlytek SDKs) is disabled by setup, and its calls to Onyx hosts get 404 or 501.

| Store | Interface(s) | Endpoints | libreboox answers |
|---|---|---|---|
| Onyx's book store | `OnyxBookStoreService` | 20 (`book/…`, `category…`) | 404, recorded as refused |
| Onyx shop | `OnyxShopContentService` | `GET books/{bookid}/download`, `POST store/book/pay` | 404, recorded as refused (`store/book/pay`: 501, recorded as unknown) |
| JD, through Onyx | `OnyxContentService`, `OnyxOrderService`, `OnyxStatsService` | 14 | `books/…`, `orders/…`, `vips/…`: 404, recorded as refused; the rest: 501, recorded as unknown |
| JD, direct | `ShopContentService` | 8 | never reaches libreboox |
| YueWen | `YueWenShopContentService` | 19 | never reaches libreboox |
| ZhiShu | `ZhiShuShopContentService` | 25 | never reaches libreboox |
| iGet (luojilab SDK) | `StandardWebArticleAPIService$API`, `AutoPointApiService`, `EmbedApiService` | 9, all with the URL set at call time | never reaches libreboox |

Owner's options: accept (the apps stay disabled), or Unenroll in the companion (back to stock) to buy or download, then put the books in a WebDAV folder libreboox publishes in the cloud library (phase 3c).

### Services the owner signs into in an app

Third-party cloud storage and calendars. They are called directly, and only after the owner signs in to that service in the BOOX app. libreboox does not touch them. The design keeps storage credentials off the tablet on purpose: the BOOX apps store them unencrypted where other apps may read them.

| Service | Interface | Endpoints |
|---|---|---|
| Outlook calendar and To Do (Microsoft Graph) | `OutlookService` | 26 |
| Google Calendar and Google Drive sign-out | `GoogleTokenRevoker` (two) | 3 |
| OneDrive | `OneDriveService` | 18 |
| OneNote | `OneNoteService` | 15 |
| Notion | `NotionService` | 17 |
| Zotero | `ZoteroService` | 22 |
| Readwise | `ReadwiseService` | 7 |
| Youdao Note | `YNoteService` | 11 |
| Baidu Pan | `BaiduYunService` | 11 |
| Aliyun Drive | `AliYunService` | 17 |

Owner's options: don't sign in (the design's choice); books from WebDAV directories reach the cloud library through libreboox instead (phase 3c). Or sign in and accept that the provider sees that traffic.

## Totals

Every row of `inventory.tsv` is in exactly one category, in its `category` column. Method: rows whose path libreboox answers today (the route tables in `crates/libreboox/src/boox/` and `boox/ai/`) are `replaced`; the rest by interface, and by path where an interface is split: the engine token calls `planned:5`, third-party SDKs and engines `kept:third-party`, stores `kept:store`, cloud-storage and calendar providers `kept:user-chosen`, firmware, app updates, MyScript, dictionaries, fonts and screensavers `kept:vendor`, everything else `blocked`. Count with `cut -f5 docs/endpoints/inventory.tsv | sort | uniq -c`.

| Category | Section | Rows |
|---|---|---|
| `replaced` | Replaced by libreboox, done | 53 |
| `planned:5` | Replaced, planned: engine research | 2 |
| `blocked` | Not replaced: blocked | 206 |
| `kept:vendor` | Cannot change: Onyx content and updates | 32 |
| `kept:third-party` | Cannot change: engines and SDKs | 22 |
| `kept:store` | Cannot change: book stores | 97 |
| `kept:user-chosen` | Cannot change: services the owner signs into | 147 |
| | **All** | **559** |

Of these, 53 rows get a working answer from libreboox today, 274 more reach libreboox and are refused and recorded, 230 go to a third party and never reach it, and 2 are Onyx calls to a URL set at call time, which libreboox never hands out.
