# Phase 3 AI: tablet checklist

The AI shapes come from static research. Each row below is checked on the tablet; then [endpoints.md](../endpoints.md) changes `done, tablet: pending` to `done`.

**Before:** the tablet is set up (guide section 9); AI is configured with every model, including images and transcription (guide section 13); **Capture** is on. Afterwards turn capture off and delete its files.

**Endpoints:** repeat the Chat, Translation and Book summary rows below with a second endpoint as well: add it under **Integrations, AI**, **Refresh** it, choose one of its models in the dropdown for that feature (and as a tablet model), and confirm the answer comes from that endpoint (its own log, or the capture). Remove an endpoint that is still in use: libreboox refuses, naming the feature. A 2026.12.6 setup shows its old models in the dropdowns after the update.

**How:** do the action on the tablet, then look in `<data_dir>/ai-capture/<day>.jsonl` for lines with the route shown (`"route":"…"`; `from_tablet` is the request, `to_tablet` the answer). Result: `confirmed`, or `differs:` and a note.

**Status (2026-12-15):** first rows checked with libreboox 2026.12.18: translation in the reader works (ONYX provider), the reading assistant answers, its `init` differs (below). Everything else is open, Book summary first (2026.12.18 changed its settings document).

Marks: **inferred** follows from the code's shapes but was never seen; **guess** is libreboox's choice.

## Chat (`sendMessageWithStream`)

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `POST service/sendMessageWithStream` | Lines are cumulative, the last wins (inferred); a repeated line as keepalive is accepted (guess); `totalWord` = character count (guess). | The answer grows smoothly and ends complete. A model thinking for over 60 s does not time out. History continues across questions. Reader "ask", notes "writing" (empty `TextList`: the custom prompt is the question) and dictionary "asking" all answer. | `/service/sendMessageWithStream` | |

## Reading assistant

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `POST service/ai/reading`, `init` | `init` is told apart by `Action` (inferred). | Opening the assistant stores a prompt; the first question uses it. | `/service/ai/reading` || differs 2026-12-15: each time the selection popup opens, an `init` arrives without the device bearer and gets 401 (capture, tablet log `ReadingInitAssistantChatAction: Unauthorized`); the tablet's token itself is valid (200 on the same server). The assistant still answers when opened. Cause on the tablet side not found. |
| `POST service/ai/reading`, chat and highlight | Deltas, then a final line with the full text, the follow-up phase and an empty final line (inferred); image URL form (inferred/guess); `ContextWindow` counts characters (guess). Does the tablet send `HistoryMessages` on a follow-up question? | Text grows by deltas without repeats. Three follow-up chips appear and can be tapped. Highlight "deep read" and "example" answer. A photo of a page is answered by the images model. | `/service/ai/reading` | |

## Translation

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `POST service/translateViaStream` | Lines are cumulative, the last wins (inferred); how often lines may come (libreboox: at most one per 250 ms, one per finished text, keepalive after 20 s); the error is read from `result_code` and `ResponseMetadata.Error` (inferred). | Reader and dictionary with the Volcengine provider translate a word, a sentence, a paragraph. A failing endpoint shows an error, not a hang. | `/service/translateViaStream` || confirmed in the reader 2026-12-15 (libreboox 2026.12.18, ONYX, a selection of several paragraphs). Needed the `feishuFY` quota fix: before it the tablet sent nothing ("Fehler beim Abrufen der Daten"). Dictionary, a failing endpoint and the line timing not checked. |
| `POST service/translate` | `DetectedSourceLanguage` empty when the source is automatic (guess). | As above, where the app does not stream; a long paragraph does not time out (non-streamed, no keepalive). | `/service/translate` | |

## Conversations, lists, anonymous id

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `GET users/anonymousId` | — (shape seen) | The AI chat opens. | `/users/anonymousId` | |
| `POST`, `PUT`, `DELETE service/ai/conversation…`, `POST …/interrupt` | `PUT`, `DELETE`, `interrupt` answer the string `"ok"` (guess). | A conversation created on the tablet is listed, renamed and deleted. Interrupt stops the text. | `/service/ai/conversation`, `/service/ai/conversation/{id}`, `/service/ai/conversation/{id}/interrupt` | |
| `GET service/ai/conversation`, `GET …/{id}/record`, `DELETE …/record/{id}` | `count` = all matches (guess); `recordId` is an "older than" cursor (inferred). | History loads after an app restart; scrolling back loads older messages; one message can be deleted. | `/service/ai/conversation/{id}/record`, `/service/ai/conversation/{id}/record/{id}` | |
| `GET service/ai/modelConfig` | `isNormal` marks the preselected model (inferred). | The model picker shows the owner's names, the default preselected. | `/service/ai/modelConfig` | |
| `GET ai/prompt/list` | Meaning of `wordCount` and `unloginCacheDays`; the default row "Ask" (guess). | The prompt chips show the owner's prompts. | `/ai/prompt/list` | |

## Book summary

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `aliyunAI` document (Sync Gateway) | Fields besides `msgType`, `key`, `clusterLang`, `configStatus`, `active`, `updatedAt`, and the channel `<uid>-MESSAGE` (inferred; proven for message type 6 only). Since 2026.12.18 `content` is sealed in the tablet's cloud-config format (proven from the vendor code: the tablet decrypts it first; plain JSON made its lookup fail). | "Summarise book" uses libreboox at all (if the upload never comes, the tablet did not take the document). | — (check the upload below) | |
| `POST /compatible-mode/v1/files` | — (shape seen) | The upload arrives: a `from_tablet` line with a `multipart/form-data` size only (the key header is never captured), then `to_tablet` status 200 (401: wrong key). | `/compatible-mode/v1/files` | |
| `GET bookparse/query` | — | The second request for the same book skips the upload. | `/bookparse/query` | |
| `POST bookparse/async`, `GET bookparse/record/{id}` | `status` 1 done / 0 processing (inferred); `analysis` holds an inner JSON string (inferred). | The tablet polls, then shows summary, key points, chapters and follow-up questions. | `/bookparse/async`, `/bookparse/record/{id}` | |
| `GET bookparse/usageInfo`, `POST bookparse/activate`, `GET bookparse/log` | Quota times and the log's `createdAt` format (guess). | No quota warning; the log view lists the book. | `/bookparse/usageInfo`, `/bookparse/activate`, `/bookparse/log` | |
| Remove a device | — | After **Remove** on the Devices page, its old key gets 401; a set-up tablet gets the new key. | `/compatible-mode/v1/files` | |

## Meeting minutes

| Endpoint | To confirm (inferred / guess) | On the tablet | Capture `route` | Result |
|---|---|---|---|---|
| `GET service/ai/meetings/options` | — (option keys are free) | Notes, AI minutes shows Summary, To-dos, Decisions. | `/service/ai/meetings/options` | |
| `POST service/ai/meetings/minutes` | `images`: libreboox reads only strings (URLs); objects are dropped. Which does the tablet send? | Generates from handwritten pages. Does a WeChat prompt appear? (Note it; the guide says to dismiss it.) | `/service/ai/meetings/minutes` | |
| `GET service/ai/meetings/queryMinutes` | Status 0 waiting / 3 generating (inferred); the result is Markdown (inferred). | The text shows when done. | `/service/ai/meetings/queryMinutes` | |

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
| `GET service/asr/languages` | Language codes (guess). | Six languages listed. | `/service/asr/languages` | |
| `POST service/asr/createTask` | The `/api/1/` base (inferred); PCM framing: 16-bit mono WAV (guess). | "Transcribe" on a saved recording creates a task. Live dictation still says it is unavailable. | `/service/asr/createTask` | |
| `POST service/asr/getTask` | `taskStatus` values `ONGOING`, `COMPLETED`, `FAILED` (inferred). | The tablet polls until done. | `/service/asr/getTask` | |
| `GET service/asr/result/{id}` | Fetched without a token is accepted (guess). | Timed paragraphs show. | `/service/asr/result/{id}` | |
