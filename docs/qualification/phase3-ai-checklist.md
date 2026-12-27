# Phase 3 AI: tablet checklist

The AI shapes come from static research. Each row below is checked on the tablet; then [endpoints.md](../endpoints.md) changes `done, tablet: pending` to `done`.

**Before:** the tablet is set up (guide section 9); AI is configured with every model, including images and transcription (guide section 13); **Capture** is on. Afterwards turn capture off and delete its files.

**Endpoints:** repeat the Chat, Translation and Book summary rows below with a second endpoint as well: add it under **Integrations, AI**, **Refresh** it, choose one of its models in the dropdown for that feature (and as a tablet model), and confirm the answer comes from that endpoint (its own log, or the capture). Remove an endpoint that is still in use: libreboox refuses, naming the feature. A 2026.12.6 setup shows its old models in the dropdowns after the update.

**How:** do the action on the tablet, then look in `<data_dir>/ai-capture/<day>.jsonl` for lines with the route shown (`"route":"…"`; `from_tablet` is the request, `to_tablet` the answer). Result: `confirmed`, or `differs:` and a note.

**Status (2026-12-15, evening):** checked on the tablet with libreboox 2026.12.18 (tablet side only; capture lines are the owner's check). Chat, reading assistant, translation, conversations and lists work; two libreboox bugs found and fixed in 2026.12.19 (history roles and parts; prompt list rows), both confirmed on the tablet 2026-12-16. Book summary and transcription are not reachable: the apps offer them only in the China cluster (`lang` `zh`); meeting minutes sit behind the launcher's Beta features, fed by `service/noteLab/features` (404). Owner decision 2026-12-15: both are on the [roadmap](../roadmap.md) (meeting minutes; the `zh` switch for further evaluation). Error-message rows and the second endpoint need server-side changes by the owner.

Marks: **inferred** follows from the code's shapes but was never seen; **guess** is libreboox's choice.

## Chat (`sendMessageWithStream`)

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `POST service/sendMessageWithStream` | Lines are cumulative, the last wins (inferred); a repeated line as keepalive is accepted (guess); `totalWord` = character count (guess). | The answer grows smoothly and ends complete. A model thinking for over 60 s does not time out. History continues across questions. Reader "ask", notes "writing" (empty `TextList`: the custom prompt is the question) and dictionary "asking" all answer. | `/service/sendMessageWithStream` | differs 2026-12-15 (libreboox 2026.12.18): answers stream and end complete in the AI chat. History did not continue: the model saw the earlier questions but not its own answers. ksync builds `HistoryMessages` from its local records with the record owner as role (`convertToHistoryMessage`: `ai` for answers); libreboox took only `assistant`. Fixed in 2026.12.19; history confirmed 2026-12-16 (libreboox 2026.12.19): in a new conversation the model named a random animal ("Eule"), and asked which animal its last answer named, it answered "Eule". Notes "writing", dictionary "asking" (the reader's dictionary panel opens the reading assistant; the dictionary app has no AI entry without dictionaries) and a model thinking over 60 s not checked. |

## Reading assistant

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `POST service/ai/reading`, `init` | `init` is told apart by `Action` (inferred). | Opening the assistant stores a prompt; the first question uses it. | `/service/ai/reading` | differs 2026-12-15: each time the selection popup opens, an `init` arrives without the device bearer and gets 401 (capture, tablet log `ReadingInitAssistantChatAction: Unauthorized`); the tablet's token itself is valid (200 on the same server). The assistant still answers when opened. Cause (ksync, static): `ReadingInitAssistantChatAction.n` builds its own client with `ServiceFactory.getCustomTimeoutRetrofit` (a new OkHttp client without the token header that `getSpecifyService` clients get), and `initAssistantReading(bean)` takes no header: the tablet never sends a bearer with `init`. Harmless: libreboox ignores `SystemInfo`. On 2026-12-15 later no `init` was logged at all. |
| `POST service/ai/reading`, chat and highlight | Deltas, then a final line with the full text, the follow-up phase and an empty final line (inferred); image URL form (inferred/guess); `ContextWindow` counts characters (guess). Does the tablet send `HistoryMessages` on a follow-up question? | Text grows by deltas without repeats. Three follow-up chips appear and can be tapped. Highlight "deep read" and "example" answer. A photo of a page is answered by the images model. | `/service/ai/reading` | confirmed on the tablet 2026-12-15, except as noted: text grows without repeats; three follow-up chips come and a tapped one is asked (with three new ones); highlight "Tiefenanalyse" and "Zum Beispiel" answer; the "Inhaltszusammenfassung" chip answers (scene `summary`). The tablet sends `HistoryMessages` (local records, role `ai` for answers, `content` as parts); libreboox dropped both: fixed on branch `ai-history-and-prompts`. Seen: the follow-up chips came in English for a German answer, one new chip repeated the question just asked, "example" read like completing the sentence (prompt quality). Photo of a page not checked. |

## Translation

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `POST service/translateViaStream` | Lines are cumulative, the last wins (inferred); how often lines may come (libreboox: at most one per 250 ms, one per finished text, keepalive after 20 s); the error is read from `result_code` and `ResponseMetadata.Error` (inferred). | Reader and dictionary with the Volcengine provider translate a word, a sentence, a paragraph. A failing endpoint shows an error, not a hang. | `/service/translateViaStream` | confirmed in the reader 2026-12-15 (libreboox 2026.12.18, ONYX, a selection of several paragraphs). Needed the `feishuFY` quota fix: before it the tablet sent nothing ("Fehler beim Abrufen der Daten"). Dictionary app, Übersetzung tab confirmed 2026-12-15: a word and a sentence (ONYX is ksync's `VolcengineTranslateProvider`, about 0.5 s). A failing endpoint and the line timing not checked. |
| `POST service/translate` | `DetectedSourceLanguage` empty when the source is automatic (guess). | As above, where the app does not stream; a long paragraph does not time out (non-streamed, no keepalive). | `/service/translate` | |

## Translation engines, QR sharing and BooxDrop

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `translate` document (Sync Gateway), key `feishuFY` | The channel and the other fields (inferred, as for `aliyunAI`). | With a translation model set and the tablet synced, the engine list of the reader's translation shows only ONYX, and it is selected without a tap. | | |
| `POST url`, then `GET /s/<token>` | The answer's shape (proven from the vendor code). | Share a screenshot from NeoReader as a QR code; the code opens the picture on a phone. The same with a PDF exported from Markdown. | not an AI route | |
| `POST url` with a bitvault set | The answer's shape (as above). | The same two shares; the code opens the paste on the bitvault. | not an AI route | |
| Message documents (`msgType` 2) and presigned GET | The channel and the fields of the product (proven from the vendor code); the backdated `updatedAt` makes BooxDrop sign the address (inferred). | Send a PDF under Integrations → Send to tablet and sync. BooxDrop lists it and downloads it without a tap; the file opens. | not an AI route | |
| `GET push/message`, `POST push/message/batchDelete` | The answers' shapes (proven from the vendor code). | Search the file in BooxDrop, then delete it there: it disappears from Send to tablet too. | not an AI route | |

## Conversations, lists, anonymous id

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `GET users/anonymousId` | — (shape seen) | The AI chat opens. | `/users/anonymousId` | confirmed on the tablet 2026-12-15: the AI chat opens. |
| `POST`, `PUT`, `DELETE service/ai/conversation…`, `POST …/interrupt` | `PUT`, `DELETE`, `interrupt` answer the string `"ok"` (guess). | A conversation created on the tablet is listed, renamed and deleted. Interrupt stops the text. | `/service/ai/conversation`, `/service/ai/conversation/{id}`, `/service/ai/conversation/{id}/interrupt` | confirmed on the tablet 2026-12-15: a new conversation is listed (named after its first question), renamed (kept after an app restart) and deleted (confirmation, gone after a restart); stop while waiting shows "Generierung beendet". Whether `interrupt` reached libreboox: capture. |
| `GET service/ai/conversation`, `GET …/{id}/record`, `DELETE …/record/{id}` | `count` = all matches (guess); `recordId` is an "older than" cursor (inferred). | History loads after an app restart; scrolling back loads older messages; one message can be deleted. | `/service/ai/conversation/{id}/record`, `/service/ai/conversation/{id}/record/{id}` | confirmed on the tablet 2026-12-15, except paging: history loads after an app restart (may come from ksync's local store); one message deleted at once (no confirmation). Scrolling back to older pages not checked: no conversation longer than a page. |
| `GET service/ai/modelConfig` | `isNormal` marks the preselected model (inferred). | The model picker shows the owner's names, the default preselected. | `/service/ai/modelConfig` | confirmed on the tablet 2026-12-15: KI-Modell lists the owner's names (GPGPU-qwen3.8, Claude Sonnet), Claude Sonnet ticked. Whether that is the default (`isNormal`) or an earlier choice: the owner compares with the AI page. "Wörteranzahl (100000)" shows `wordCount`. |
| `GET ai/prompt/list` | Meaning of `wordCount` and `unloginCacheDays`; the default row "Ask" (guess). | The prompt chips show the owner's prompts. | `/ai/prompt/list` | differs 2026-12-15: under "Was ich tun kann" only a bare ✦, no text. ksync reads each row as `AssistantConfigInfo$PromptInfo` (`key`, `desc`, `scene`, `id`, `lang`, …) and makes `AssistantPrompt(key, desc)`; libreboox sent `name`/`title`. Fixed in 2026.12.19 (rows `key`, `desc`, `scene`); confirmed 2026-12-16 (libreboox 2026.12.19): a new conversation shows "✦ Ask" under "Was ich tun kann". |

## Book summary

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `aliyunAI` document (Sync Gateway) | Fields besides `msgType`, `key`, `clusterLang`, `configStatus`, `active`, `updatedAt`, and the channel `<uid>-MESSAGE` (inferred; proven for message type 6 only). Since 2026.12.18 `content` is sealed in the tablet's cloud-config format (proven from the vendor code: the tablet decrypts it first; plain JSON made its lookup fail). | "Summarise book" uses libreboox at all (if the upload never comes, the tablet did not take the document). | — (check the upload below) | not reachable 2026-12-15: the tablet offers full-book analysis only when its cluster `lang` is `zh`. `ClusterFeatures.supportReadingAssistant` reads the feature table each app carries (`res/raw/dataconfig_go103_2.json`: `READING_ASSISTANT` only under `zh`; `en`/`eu` have only `SPEAKER_SEPARATION`), and libreboox's `lang` is `libreboox_…`. Tablet log: `not support by cluster`, `isShowFullAnalyze = false`. A stock EU tablet has no book summary either. On the roadmap (see Status). |
| `POST /compatible-mode/v1/files` | — (shape seen) | The upload arrives: a `from_tablet` line with a `multipart/form-data` size only (the key header is never captured), then `to_tablet` status 200 (401: wrong key). | `/compatible-mode/v1/files` | not reachable 2026-12-15 (see the `aliyunAI` row). |
| `GET bookparse/query` | — | The second request for the same book skips the upload. | `/bookparse/query` | not reachable 2026-12-15 (see the `aliyunAI` row). |
| `POST bookparse/async`, `GET bookparse/record/{id}` | `status` 1 done / 0 processing (inferred); `analysis` holds an inner JSON string (inferred). | The tablet polls, then shows summary, key points, chapters and follow-up questions. | `/bookparse/async`, `/bookparse/record/{id}` | not reachable 2026-12-15 (see the `aliyunAI` row). |
| `GET bookparse/usageInfo`, `POST bookparse/activate`, `GET bookparse/log` | Quota times and the log's `createdAt` format (guess). | No quota warning; the log view lists the book. | `/bookparse/usageInfo`, `/bookparse/activate`, `/bookparse/log` | not reachable 2026-12-15 (see the `aliyunAI` row). |
| Remove a device | — | After **Remove** on the Devices page, its old key gets 401; a set-up tablet gets the new key. | `/compatible-mode/v1/files` | not reachable 2026-12-15 (see the `aliyunAI` row). |

## Meeting minutes

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `GET service/ai/meetings/options` | — (option keys are free) | Notes, AI minutes shows Summary, To-dos, Decisions. | `/service/ai/meetings/options` | not reached 2026-12-15: the notes app shows AI minutes only when the global setting `key_enabled_beta_features` holds `MEETING_NOTE` (`NoteConfig.getEnableMeetingNote`). The launcher's Beta features page writes it, from `GET service/noteLab/features`, which libreboox answers 404 (research, static). Then a WeChat confirm appears when no WeChat is bound (`MeetingMinutesPopup`). On the roadmap (see Status). |
| `POST service/ai/meetings/minutes` | `images`: libreboox reads only strings (URLs); objects are dropped. Which does the tablet send? | Generates from handwritten pages. Does a WeChat prompt appear? (Note it; the guide says to dismiss it.) | `/service/ai/meetings/minutes` | not reached (see the options row). |
| `GET service/ai/meetings/queryMinutes` | Status 0 waiting / 3 generating (inferred); the result is Markdown (inferred). | The text shows when done. | `/service/ai/meetings/queryMinutes` | not reached (see the options row). |

## Error messages

libreboox puts a sentence in the answer's `message` (and, for a book summary, in `errorMessage`). The guide says only that it is sent; these rows record what the tablet shows.

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| Any AI route, code `100004` | The tablet shows the envelope's `message` (guess). | With the chat model Off, ask in the AI chat; with the summary model Off, summarise a book. Note the text shown: "AI is not set up in libreboox." or the tablet's own. | `/service/sendMessageWithStream`, `/bookparse/async` | |
| Any AI route, code `100008` | As above (guess). | Point an endpoint at an address that answers 429 (or turn the endpoint off) and ask in the chat. Note the text shown ("The AI endpoint is rate-limiting; try again later." / "The AI endpoint did not answer."). | `/service/sendMessageWithStream` | |
| Failed jobs: `queryMinutes` status 2, `getTask` `FAILED`, `bookparse/record` status 2 | The minutes and transcription polls carry the sentence in the envelope's `message` with code `0` (guess: the tablet reads it at all); the book summary's in `errorMessage` (inferred). | Let a minutes, transcription and book-summary job fail (endpoint off). Note what each shows; compare with the job list on the AI page. | `/service/ai/meetings/queryMinutes`, `/service/asr/getTask`, `/bookparse/record/{id}` | |

## Transcription of recordings

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `GET service/asr/languages` | (now under Dictation, below) | | `/service/asr/languages` | not reachable 2026-12-15: transcription is in the notes app only (the voice recorder has none), behind `SPEECH_TO_TEXT`, which the feature table has only under `zh` (as the Book summary rows). On the roadmap (see Status). |
| `POST service/asr/createTask` | The `/api/1/` base (inferred); PCM framing: 16-bit mono WAV (guess). | "Transcribe" on a saved recording creates a task. | `/service/asr/createTask` | not reachable (see the languages row). |
| `POST service/asr/getTask` | `taskStatus` values `ONGOING`, `COMPLETED`, `FAILED` (inferred). | The tablet polls until done. | `/service/asr/getTask` | not reachable (see the languages row). |
| `GET service/asr/result/{id}` | Fetched without a token is accepted (guess). | Timed paragraphs show. | `/service/asr/result/{id}` | not reachable (see the languages row). |

## Dictation

Set a **Transcription** model, let the tablet sync, then use the microphone key of the BOOX keyboard in any text field.

| To confirm | On the tablet | If not | Result |
|---|---|---|---|
| The tablet picks libreboox's engine (inferred from the vendor code). | The microphone key starts listening without an error. | **Requests** shows whether `service/asr/token` or `service/asr/languages` was asked; the log says "Dictation failed" with a reason. | |
| The engine sends 16-bit PCM and the documented messages (guess: it is a native library outside the APK). | Text appears while speaking and stays when you pause. | The log names a refused format. | |
| The language list. | German can be chosen; the text comes in German. | | |
| Spaces. libreboox ends each sentence with one. | Two sentences in a row are separated by exactly one space. | | |
| A revoke replaces the key. | After revoke and Undo, dictation works again once the tablet has synced. | | |

## Page OCR

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `pageOcr` document (Sync Gateway), key `feishuPageOCR` | The channel and the other fields (inferred, as for `aliyunAI`). | With a language ticked and the tablet synced, start **Online Recognition** on a scanned page. If no `service/ocr` arrives, the tablet did not find the document. | | |
| `POST service/ocr` | The answer's shape (proven from the vendor code). | The recognised text can be selected, the marks lie on the words, words and lines are separated by one space, umlauts are right. | `/service/ocr` | |
| `POST service/ocr`, a crop | Same route as a page (proven from the vendor code). | OCR of a cropped part. | `/service/ocr` | |
| `POST service/ocr`, code `100004` | The tablet shows `message` (guess). | Untick every language, do not sync, and try again. Note the text shown. | `/service/ocr` | |
