# Plan: engram on the BOOX tablet, and libreboox ↔ engram

Status: **proposed, not approved.** Decisions marked *open* are the owner's; each carries a recommendation.
Written 2026-12-19. The same file is on branch `claude/boox-engram-plan` in both `engram` and `libreboox`
(`docs/plans/2026-12-boox-engram.md`); the work spans both repositories, so whichever is open shows the whole plan.

Nothing here has been built. An earlier attempt (implementation started without a plan) was stopped and discarded.

## Goal

1. engram's Android app runs on a BOOX tablet: pairs without a camera, and reads well on e-ink.
2. The stock BOOX apps reach engram through libreboox, with no tablet changes: ask your notes, keep a passage, and
   a reading assistant grounded in your notes.
3. engram's reminders and dated events show up in calendar apps, the BOOX calendar first.

## Facts this plan rests on (checked in the code, 2026-12-19)

- **engram API tokens have no scopes.** `api_tokens` (`engram/src/store/control_schema.sql`) has no scope column:
  every token reads, writes and deletes the whole base. A token stored in a calendar app would be a full key.
- **The web pairing page has no tappable link.** `engram/src/web/templates/app.html` shows a QR and
  a copy button for `engram://pair?o=…&c=…&v=…` (`engram/src/web/app.rs` `pair_uri`). The app already has an intent
  filter for the link and treats a linked code as an offer that needs a press (`PairScreen.kt`, `arrival(byLink)`).
- **The scanner cannot cope without a camera.** `engram/android/.../ui/Scanner.kt` asks for CAMERA unconditionally,
  then `ProcessCameraProvider.getInstance(ctx).get()` and `bindToLifecycle(…, DEFAULT_BACK_CAMERA, …)` run in a
  main-executor listener with no try/catch. On a device without a back camera this is expected to throw and end
  the app. The owner saw a crash on pairing on a BOOX tablet; no logcat yet, so this is the likely cause, not the
  confirmed one. The manifest already declares `android.hardware.camera.any` not required.
- **engram's Android theme is not e-ink friendly.** `ui/Theme.kt`: cream background `#F8F6F1`, muted `#6C6C65`,
  `primaryContainer = 0x1A386889` (10 % alpha, invisible on e-ink); indeterminate `LinearProgressIndicator` in
  `AskScreen.kt:173`, `Reading.kt:77`; Ask redraws per token.
- **libreboox owns the tablet's AI routes** (`libreboox/crates/libreboox/src/boox/ai/`, `ROUTES` in `mod.rs`).
  Chat (`chat.rs`) and the reading assistant (`reading.rs`) are confirmed on the tablet (phase-3 checklist,
  2026-12-15). Own prompts are `settings::Prompt { name, title, scene, template }`; the tablet picks one by name
  (`PromptType` in chat; `Scene` / `HighlightType` in reading, see `reading.rs` header). The prompt list
  (`lists.rs`) returns own prompts of the asked `scene`.
- **Own prompts in the tablet's chip list are not yet confirmed**: the row shape was fixed on branch
  `ai-history-and-prompts` and still needs a check on the tablet (checklist row `GET ai/prompt/list`).
- **The reader's highlight actions are the tablet's own** ("deep read", "example"; checklist row
  `POST service/ai/reading`). libreboox can change what a `HighlightType` answers (an own prompt of that name);
  whether the highlight menu ever lists own prompts is unknown.
- **libreboox keeps no note content** by design (`notes.rs`: counts only, "never titles or content"). Nothing in
  this plan changes that; handwriting is out of scope.
- **The BOOX calendar app supports CalDAV accounts** (`libreboox/docs/endpoints.md`, row "Calendar holidays":
  "Events in CalDAV accounts set up in the calendar app are not affected"). How strict its client is, is unknown.
- **engram moments**: reminders (`kind` due) and dates (`kind` event), `at` + IANA `tz`, RRULE subset, done/undone,
  snooze (`engram/docs/api.md`, `engram/src/store/moments.rs`).

## Stage 0: checks on the tablet (no code)

| # | Check | Decides |
|---|---|---|
| 0.1 | With the current libreboox release: do own prompts show as chips in the AI chat? (checklist row `GET ai/prompt/list`) | how "Ask my notes" is reached (Stage 3) |
| 0.2 | Add an own prompt with a `highlight`-type scene, and one named like an existing `HighlightType`. Does the reader's highlight menu list the first? Does the second replace the action's answer? Record the `Scene` / `HighlightType` values seen (AI page, "Seen from the tablet"). | how "Keep" is reached from a highlight (decision c) |
| 0.3 | BOOX calendar app: can it add a CalDAV account for any server (URL, user, password)? Note what it asks for. Optional: point it at any existing CalDAV server (e.g. Nextcloud) and see whether events and to-dos show. | whether Stage 4 is worth it, and VEVENT vs VTODO (decision f) |
| 0.4 | Optional: `adb logcat -b crash` while pairing the current engram APK. | confirms the Stage 1 cause |

Write the results into `libreboox/docs/qualification/` (0.1, 0.2) and into this plan (0.3, 0.4).

**Results (2026-12-19, BOOX Go 10.3, libreboox 2026.12.24):**
- 0.1 positive, with a limit. An own prompt with scene `conversation` shows as a chip under a new chat, but only
  after the chips' refresh icon (the app caches the list). Tapping the chip only types the chip's title into the
  box; the answer did not follow the prompt's template ("Answer in one sentence"), so the chip probably sends no
  prompt name. To confirm: does **Seen from the tablet** show a "Chat, prompt name" row for it?
- 0.2 open. Baseline: on a selection, the reader's Ai tab offers exactly **Tiefenanalyse** (`deep_read`) and
  **Zum Beispiel** (`example`). The test prompts could not be added: the Add a prompt form hid its button below
  the preview and offered only `conversation` as scene (fixed separately in libreboox, `fix/ai-prompt-form`).
  Both actions answered as if the button label plus the selection were a chat question ("Tiefenanalyse für").
  To redo once the form fix is on the server.
- 0.3 positive. The BOOX calendar (`com.onyx.mail`) already holds the owner's CalDAV (Nextcloud) account,
  read-only calendars included. Its **Erinnern** tab lists CalDAV to-dos (VTODO) with due date, a done circle,
  a done list and a "CalDAV" label. This points decision (f) toward VTODO with DUE.
- 0.4 not needed: Stage 1 found the cause in the code (no camera, `CameraX` throws) and was confirmed on the
  tablet (0 camera devices, no crash after the fix).

## Stage 1: engram Android, pairing without a camera (repo engram; small; first)

Requirement (owner, 2026-12-18): the app never crashes for want of a camera, and offers another way to pair.

1. `ui/Scanner.kt`
   - Show the scanner only with `PackageManager.FEATURE_CAMERA_ANY`; never request CAMERA without one.
   - Choose the camera: back if `provider.hasCamera(DEFAULT_BACK_CAMERA)`, else front, else none.
   - `getInstance().get()` and `bindToLifecycle` inside try/catch; on failure report "unavailable" to the caller.
   - Permission refused → "unavailable" as well.
   - Put the decision in a pure function (`scannerState(hasFeature, permission, bindResult)`) so it can be tested.
2. `ui/PairScreen.kt`
   - When the scanner is unavailable, lead with the other route instead of an empty viewfinder: "Open
     `<origin or 'your engram'>`, Settings → Pair the app, in this tablet's browser and tap the link." Then the
     paste field and Pair button, as now.
   - Audit the rest of the first-run path for crashes on an Android 11–13 device without Google services
     (BOOX may lack them): `Engram.pair`, the mode chooser and contained mode (no native core in a plain build),
     push / UnifiedPush registration, `POST_NOTIFICATIONS` (API 33+ only), any API above minSdk 29.
3. Server: `src/web/templates/app.html` — render the pair URI as a tappable link (`<a href="engram://pair?…">`)
   beside the QR and the copy button, with one line: "On the device itself: tap to open the app." Check the CSP
   allows it and that the link opens `PairScreen` with `byLink = true` (one confirm press, `PairOffer`).
   (Checked 2026-12-19: `pair.html` is the browser extension's pairing page and has no QR or `engram://` URI; the
   CSP sets no `navigate-to`, so it does not block the link.)
4. If the code is too long to type by hand (check the `c` length), note it; a short typeable code is a follow-up,
   not part of this stage. (Checked 2026-12-19: `c` is 32 random bytes, 43 base64url characters, valid two minutes;
   the whole link is over 100. Not typeable: the routes are the link and paste.)

Tests: unit tests for the scanner decision and for `arrival()` with a link; a server test that the page carries
the link (`src/web/app.rs` tests already assert the URI). Commands (engram `AGENTS.md`, `android/README.md`):
`./gradlew lintDebug testDebugUnitTest :app:assembleDebug`; `cargo test`, `cargo clippy --all-targets -- -D warnings`.
Check on the tablet: install the debug APK, pair through the browser link, then restart the app.

## Stage 2: engram Android, Paper mode for e-ink (repo engram)

A display mode; the normal look stays unchanged.

- **Switch**: stored next to the theme preference (`ui/Theme.kt` `ThemeMode`, `SettingsScreen.kt`). *Decided (a),
  owner 2026-12-19*: on by default when `Build.MANUFACTURER` or `Build.BRAND` is `ONYX` (case-insensitive), with a
  setting to turn it off.
- **Colour**: white surfaces, black text, muted text at ≥ 7:1, no translucent containers (white fill plus a 1 dp
  outline instead), state shown by weight, underline or border rather than hue; error, due and tertiary map to
  black or dark grey with a word or weight cue. Always light.
- **No motion**: ripples and indication off (`LocalIndication` / `LocalRippleConfiguration`); indeterminate
  progress bars become a static "Working…"; determinate download progress at most once a second;
  `AnimatedVisibility`, `Crossfade`, `animate*AsState` and navigation transitions instant (grep all of them).
- **Fewer refreshes**: Ask, search and decide streams redraw at most every ~700 ms or at a paragraph end, and
  always at the end.
- **Page turns**: *decided (b), owner 2026-12-19*: none. The owner's tablet (Go 10.3) has no volume or page keys;
  pages are turned with the reader's own gestures and apps are scrolled by finger, which works. engram has no
  pagination, so Stage 2 adds no key handling.
- **Type**: small sizes (`labelSmall` 12, `bodySmall` 13) +2 sp; touch targets ≥ 48 dp.
- No Onyx SDK, no new dependency.

Found while building (2026-12-19): the app had little motion to remove: three progress bars (Ask, Reading,
model downloads) and the navigation fade; no `AnimatedVisibility`, `Crossfade` or `animate*AsState`. Only Ask
streams on Android; search answers come in two reads (held copy, then server), not a stream, so only Ask is
paced. Overscroll stretch is a redraw too and is off on paper. Three spots used translucency alone (past hit
rows at 62 %, corpus gaps as a 6 % wash, the busy mic button at 50 %): on paper they become full contrast, an
outline and a grey icon. Highlights (`primaryContainer`) and code blocks (`surfaceContainer`) use an opaque light
grey rather than white plus outline: an outline per highlighted line would read as a table.

Tests: unit tests for the mode default and the stream coalescing; `-Pengram.pictures=1` screenshots of
Search, Ask, Library and Settings in both modes. Commands as Stage 1. `android/README.md` gets one paragraph.
Check on the tablet: ghosting while Ask streams, readability of muted text and chips.

## Stage 3: libreboox ↔ engram (repo libreboox; after 0.1 and 0.2)

No new tablet endpoint. Everything below happens inside the existing chat and reading handlers.

**Independence (owner, 2026-12-19):** engram and libreboox work fully on their own and do not advertise each
other. While engram is not configured in libreboox, libreboox shows nothing about it: no engram row or hint on
the AI page beyond the connection's own place, no `{notes}` in the placeholder list, no engram prompt kinds, no
status line. engram never mentions libreboox.

### 3.1 Connection
- AI integrations page: engram address (https; http only for loopback, as AI endpoints are validated) and API
  token, stored as secret `engram:token` (secret table, never logged). Test button (`GET /api/v1/status`), a
  status line, remove with Undo as the page does elsewhere.
- A small client module beside `ai/client.rs`, built the same way: no redirects, timeouts in `Timings`, permits,
  error kinds without URLs, nothing logged but the operation and error kind.
- Token (e), **decided 2026-12-19**: a full engram token named "libreboox"; no scopes for this (libreboox runs
  on the owner's own server). Whether Stage 4 needs scopes is asked at Stage 4.
- Place (owner, 2026-12-19): one folded **engram** entry at the bottom of Integrations → AI, like Add an
  endpoint; until it is filled in, nothing else mentions engram.

### 3.2 `{notes}` placeholder
- Usable in any template, own or built-in (`ai/prompt.rs` `Vars`, `render`), including Reading, which the reading
  assistant uses. Only a template containing `{notes}` calls engram.
- libreboox runs `GET /api/v1/search?q=…&limit=…` with the question (chat) or the selection and question (reading)
  and fills in numbered excerpts: title and text, about 6 hits and 6000 characters in all.
- Unreachable (d), **decided 2026-12-19: refuse.** No chat-model call; the tablet gets an error saying the notes
  could not be searched; the AI page shows the failure.
- Prompt previews on the AI page show sample notes.

### 3.3 "Ask my notes"
- The answer comes from `POST /api/v1/ask/stream`, relayed into the tablet's NDJSON lines as chat and reading
  already produce them; engram's citations appended as a short "Sources" list (titles).
- When engram abstains, the tablet shows that, with no fallback to the chat model. Interrupt stops the upstream.
  The conversation is saved as usual.

### 3.4 "Keep to engram"
- Captures the text (chat message, or the highlighted passage) with `POST /api/v1/capture`, first line
  `From "<book>" by <author>` when known. Answers "Kept in engram." plus up to 3 related notes from a follow-up
  search (titles and a short snippet), leaving out the one just kept. engram's duplicate answer is passed on as
  it is. No chat-model call.

### 3.5 How 3.3 and 3.4 are reached, decided (c) 2026-12-19
- A chip only types its title into the chat box (0.1), so an own prompt is picked by the prompt name the chat
  sends, or else by a message that starts with the prompt's title.
- A kind on own prompts — `model` (today, the default), `engram_ask`, `engram_keep` — with serde
  default so existing settings load unchanged; chosen in Add / Edit prompt. The owner names them and picks their
  scene.
- If 0.2 shows the highlight menu lists no own prompts, "Keep" from a highlight means giving an existing
  `HighlightType` (e.g. "example") the `engram_keep` kind, which takes that action away. Only with the owner's
  agreement.
- A kind that needs engram while engram is not configured answers like the existing "not set up" code (100004),
  with an engram sentence.

### 3.6 Found while building (2026-12-19, branch `feat/engram` on `fix/ai-prompt-form`)
- "Ask my notes" uses `POST /api/v1/ask` in one piece, not the stream: no SSE parser, keepalives cover the wait,
  and one finished answer reads better on e-ink than a growing one. Interrupt drops the call.
- A chat prompt is picked by name or by the title that opens the message (0.1), for every own prompt, not only
  engram's: the chips were unusable before.
- engram's prompt kinds need no template; Edit keeps a prompt's kind (it is chosen when adding).
- libreboox's guide names engram without a link (independence).

### 3.6 Before writing the client
Read engram's contract for the exact shapes: `engram/docs/api.md` (search rows, ask stream events, capture body and
answer, status), `engram/src/web/` for the capture door, `engram/src/auth/tokens.rs` for bearer auth.

Tests: a scripted fake engram in `tests/support/` (like `fake_ai.rs`) that records calls; tests for the
connection settings, the secret never logged (`logs.rs`), `{notes}` (configured, failing, absent → no call), ask
relay (citations, abstain, interrupt), keep (capture body with provenance, related list, duplicate). Commands
(libreboox `AGENTS.md`): `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo deny check`, `oc-check .`. Docs: guide section 13 subsection "engram", `AGENTS.md` layout lines,
`CHANGELOG.md`, a qualification checklist for the tablet checks below.
Check on the tablet: each prompt from the chat, the reading assistant with `{notes}`, keep from a highlight.

## Stage 4: engram CalDAV (repo engram; only if 0.3 is positive; the largest stage)

**Decided 2026-12-19 (owner):** (f) VTODO with DUE; (g) ticking done in the calendar completes the reminder;
(h) a snoozed reminder at the snooze end; no token scopes, any API token is the calendar password (4.1 dropped).
The owner also asked for the whole plan to be finished in one go, every PR merged and released, with the tablet
checks collected in one checklist at the end (`libreboox/docs/qualification/engram-checklist.md`).

### 4.1 Token scopes (dropped 2026-12-19: no scopes, a full token)
- A `scope` column on `api_tokens` (migration in `Control::migrate`; existing rows become `full`), a `calendar` scope
  that admits only `/dav/`, chosen when creating a token in Settings. Full tokens keep working everywhere.
- Tests: a calendar token is refused on `/api/v1/*` and `/mcp`; existing tokens unchanged.

### 4.2 CalDAV at `/dav/`
- `/.well-known/caldav` redirect; `OPTIONS` with `DAV: 1, calendar-access`; principal, `current-user-principal`,
  `calendar-home-set`; one calendar "engram" per user with `getctag` and per-item ETags that change with the moment.
- `PROPFIND` depth 0/1, `REPORT` `calendar-query` (comp-filter, time-range; when unsure return more, not less) and
  `calendar-multiget`, `GET` per item. `sync-collection` only if cheap.
- Auth: HTTP Basic, password = a calendar-scoped token, served for the token's subject (multi-user). Constant-time
  check, failures rate-limited like the API, no cookies; check how the security layer exempts bearer requests from
  the origin check and treat Basic the same way.
- Times with `TZID` and a `VTIMEZONE`, so recurrences stay right across daylight saving. Never plain UTC for a
  recurring item.
- *Open (f)*: reminders as what? **Recommended: VEVENT with a VALARM at the due time** (most calendar apps show only
  events); events (`kind` event) as plain VEVENT; VTODO only for clients that ask for VTODO (undated reminders
  only as VTODO). Revisit with the result of 0.3.
- *Open (g)*: writes from the calendar? **Recommended: read-only first.** Next step: a VTODO `STATUS:COMPLETED`
  marks the reminder done (same path as `POST /moments/{id}/done`). Never create or delete from DAV (403).
- *Open (h)*: snoozed reminders? **Recommended: shown at the snooze end.**
- A summary of the artifact as `SUMMARY`, an excerpt and a link to it (`server.public_url`) as `DESCRIPTION`.

### 4.3 `.ics` feed
`GET /dav/<user>/engram.ics`, the whole calendar in one VCALENDAR, same auth, for ICSx5-style subscriptions.

### 4.4 Settings and docs
A "Calendar (CalDAV)" line where tokens are created: the address to enter (`<public_url>/dav/`) and "use a
calendar token". `docs/api.md` section, README clients line.

Tests: iCalendar rendering (escaping, 75-octet folding, TZID/VTIMEZONE, RRULE, done, snooze), PROPFIND / REPORT
answers, auth failures, scope refusal. An end-to-end run with the Python `caldav` client against a local engram,
and the output parsed with `icalendar`. Commands as Stage 1 plus the `contained` variants from `AGENTS.md`.
Check on the tablet: add the account in the BOOX calendar, see a reminder and a recurring one, change one in
engram and see it follow. DAVx5 / Thunderbird as a second client.

### 4.5 Found while building (2026-12-19, engram `feat/caldav`, engram#171)
- engram keeps one row per occurrence: completing a recurring reminder arms its successor, and events are never
  expanded (the day page shows the row). So every row is one item with no RRULE, and UTC is exact; the TZID and
  VTIMEZONE item above is not needed.
- Paths: `/dav/principal/`, `/dav/calendars/engram/<moment id>.ics`, and the feed at `/dav/engram.ics`; the
  token says whose calendar it is, so no user segment.
- Basic is not exempted from the origin check: a browser keeps Basic credentials and sends them unasked. CalDAV
  clients send no `Origin` and no cookie, which the check already lets through.
- Basic is turned into a bearer for `/dav` only, so the token check and the OIDC allow-list stay the API's own.
- My additions, flagged in the PR: unticking reopens a reminder, and done reminders stay listed for 30 days.
- Checked end to end with Python `caldav` 3.7 against a local engram: discovery, VTODO and VEVENT, time-range,
  `complete()` marks the reminder done, create refused.
- Outside the plan: engram CI failed on every branch because the docling fork `overcuriousity/docling.rs` was
  gone from GitHub (restored as a fork of artiz/docling.rs, rev 73d773b on `engram-60-tounicode`), and
  cargo-deny on advisories published since 2026-11-29 (engram#170).

## Order and working rules

1 → 2 → 3 → 4, one stage at a time; each ends with its checks and the owner's review before the next starts.
Stage 0 runs alongside Stage 1 (it needs only the tablet). Stage 3 waits for 0.1 and 0.2; Stage 4 for 0.3.
Each stage follows its repository's `AGENTS.md` and manifest checklist.

## Open decisions (summary)

| | Decision | Recommendation |
|---|---|---|
| a | Paper mode on by default on ONYX devices | **decided 2026-12-19:** yes, can be turned off |
| b | Volume keys turn pages | **decided 2026-12-19:** no key paging at all (no keys on the tablet) |
| c | How "Ask" and "Keep" are reached | **decided 2026-12-19:** a kind on own prompts, picked by name or by title at the message's start; a highlight action only with consent, after 0.2 |
| d | `{notes}` when engram is unreachable | **decided 2026-12-19:** refuse, say the notes could not be searched |
| e | Token for libreboox | **decided 2026-12-19:** a full token; no scopes at Stage 4 either |
| f | Reminders in CalDAV | **decided 2026-12-19:** VTODO with DUE; dates as VEVENT |
| g | Writes from the calendar | **decided 2026-12-19:** ticking done completes the reminder; nothing else is written |
| h | Snoozed reminders | **decided 2026-12-19:** at the snooze end |

## Out of scope

Handwritten notes into engram; indexing whole books (engram has no EPUB reader); writing engram reminders into
BOOX calendar memos via Sync Gateway (document format unknown); a short typeable pairing code; contained mode
on the tablet (not measured; likely too heavy beyond embedding).
