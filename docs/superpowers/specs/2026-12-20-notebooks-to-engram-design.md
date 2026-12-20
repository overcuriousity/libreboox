# Notebooks to engram: design

Date: 2026-12-20. Spans three repositories: libreboox (sender), engram (receiver), libreboox-companion
(only if Stage 0 says so).

## Intent

Handwritten notebooks on the BOOX tablet should become part of the owner's engram, searchable and
answerable beside everything else, without exporting anything by hand. Once a notebook has synced
to libreboox and has not changed for a while, libreboox sends its pages to engram; engram
transcribes them with its own vision model (`[infer.vision]`) and keeps them current as the
notebook changes, is trashed, restored or deleted.

## Decisions taken with the owner

- libreboox reads notebook content. The earlier rule "only counts, never titles or content"
  (`notes.rs` module doc) is obsolete; no opt-in is needed for libreboox to read.
- engram, libreboox and the companion may all change where needed. Work inside the BOOX notes app
  (disassembly) is possible but must happen on a different development machine: avoid depending
  on it where another way exists.
- Metadata travels with the notebook: dates and times, tags, folder structure and whatever else
  the notebook record carries.
- An edited notebook **replaces** its earlier content in engram, and engram **keeps what it learned**
  about it (links to other notes, verdicts, versions).
- A notebook is sent only once its last change is **n minutes** old.
- Where the tablet already recognized handwriting, engram's vision model still transcribes the page
  and gets the tablet's text as a **hint** (option b). Drawings and other non-text content are
  described by the vision model (engram's `DESCRIBE_SYSTEM` already does this).
- Deletion: a notebook moved to the notes app's **trash** goes to engram's ordinary trash, with no
  special handling: if engram empties its trash meanwhile, that is final. Restored on the tablet,
  it is sent again: a `PUT` on a key whose source is still in engram's trash restores it (keeping
  what was learned), otherwise it creates it anew. A notebook **deleted for good** is deleted in
  engram for good, without passing through engram's trash.
- Approach A and page-by-page matching (below).
- **One way only.** Nothing flows from engram back to libreboox or the tablet. What the owner or
  engram itself changes in engram stays in engram.
- **engram's own changes win over a later tablet edit** (owner's reading of "this is in engram
  only", 2026-12-20): a piece the owner edited or marked keep-as-written is not touched by a
  replace; a piece trashed in engram is not brought back; a source deleted in engram is not
  recreated (engram remembers the key as removed and answers so; libreboox shows the notebook as
  "removed in engram" and stops sending it).
- **Merges are undone (owner, 1a).** When a page changes, is trashed or deleted, every merged
  artifact that drew on one of that page's artifacts is dissolved: its other roots, still stored,
  become active again, and engram's background duplicate pass may merge them again. The merged
  artifact's own links are lost; no other source's content is.

## Goals

1. Every live notebook (and only those) exists in engram as one source, with one image per page.
2. A change on the tablet reaches engram within n minutes of the last edit plus one sync tick.
3. Only changed pages go through the vision model again.
4. What engram learned about a notebook survives edits.
5. Trash, restore and delete on the tablet are mirrored.
6. Handwritten reminders and dates become engram moments (and so reach the BOOX calendar through
   engram's CalDAV) with no extra work.

## Non-goals

- Writing anything back into the notes app.
- A notes browser in libreboox.
- Transcription without engram (libreboox does not call a vision model itself).
- Reader highlights and related-notes-while-reading: separate projects, brainstormed after this one.

## Anti-goals (a failure even if it works)

- An edit to a notebook throws away engram's links, verdicts or versions.
- Every page is transcribed again on every change.
- engram learns BOOX-specific concepts (trash states, quiet periods, note formats). Its new API is a
  general "source with an outside key".
- engram keeps a notebook the tablet deleted for good, or loses one that is only in the tablet's
  trash.
- Titles, note text, keys or tokens in a log line (both projects' existing log rules hold).

## Approaches considered

- **A. libreboox sends, engram transcribes (chosen).** libreboox already reads the notes' changes
  feed and knows trash from deleted-for-good; it waits out the quiet period and pushes. engram gets
  a generic keyed-source API. Both change, engram stays BOOX-agnostic.
- B. engram pulls from libreboox. Rejected: engram would hold a libreboox token and BOOX logic that
  libreboox already has.
- C. libreboox transcribes and sends text. Rejected: not engram's vision model, and engram would not
  hold the page images to show beside a hit.

Within A, keeping what was learned:

- **Page-by-page matching (chosen).** Each artifact remembers its page; unchanged pages are not
  touched; on a changed page, new artifacts are matched to the old ones they continue.
- Whole-notebook matching. Rejected: more mismatches, and every page re-transcribed on every change.

## Stage 0 results (owner's server, 2026-12-20)

Key layout per notebook `<uid>/note/<doc>/…` (counts over the whole server):
`shape/<page>#<shape>#<ms>.zip` (402), `point/<page>#<id>#points` (304, binary),
`virtual/page/pb/<id>` (83), `template/json/<page>.template_json` (58), `pageModel/pb/<id>` (44),
`virtual/doc/pb/<doc>` (24), `<doc>.png` (24), `note/templateRes/<name>.svg` (21),
`resource/data/<id>.png` (5), `resource/pb/<id>#<n>` (3), `toc/pb/<doc>` (1). Channel
`<uid>-NOTE_TREE` holds the `NoteModel`; `<uid>-NOTE` is empty.

What follows from it:
- **No page images are uploaded.** `<doc>.png` is one 499×666 cover thumbnail per notebook. Pages
  must be **rendered from strokes on the server** (source 2 below). Prior art: the Rust crate
  `boox-note-parser` (Apache-2.0, work in progress, reverse-engineered from the notes app's `.note`
  export, which uses the same shape-zip / `#points` / `virtual/page/pb` layout) and the
  boox-note-optimizer project's format notes. Decoding and rendering is libreboox work, proven first
  by a spike on a test notebook.
- **Per-page change marker exists:** `notePageInfo.pageInfoMap[<page>].lastModifyTime`; page order
  is `pageNameList`; each page has `width`, `height` and `layerList[]{id, show}`: hidden layers are
  not rendered.
- **Inserted pictures** are `resource/data/*.png` (with `resource/pb` placement): composited into
  the page render, so the vision model describes them.
- **Backgrounds** (`template_json`, `templateRes/*.svg`, `noteBackground`): my call, not rendered;
  strokes and pictures on white read best.
- **Shape zips** (owner's backup, all 38 notebook records, 2026-12-20) hold one protobuf member
  each, with embedded JSON beans: per stroke a bounding box, line style, pen settings (dpi 320,
  pressure up to 4096) and a transform matrix; the points themselves are in `#points`.
  Other shape kinds found: **text boxes** (49; font, size, `textConvertType`, `textConverted`, the
  text itself as a plain protobuf string), **date stamps** (`timestampBean.formattedStr`, 4),
  **inserted pictures** (a bean naming `resource/data/<id>.png`), **lasso/fill shapes**
  (`featureCollection`) and **references to shapes on other pages** (`shapeSrcBean`).
- **Text boxes are exact text**: their text is sent as part of the page's hint, marked as exact
  (typed or converted on the tablet), and they are drawn into the page image too. In this data
  every text box has `textConverted: false` and `textConvertType: NONE`, so no handwriting
  conversion result was found; handwriting recognition that is not converted into a text box
  does not appear to sync. The hint is therefore: text boxes and date stamps, read exactly.
- **No tags field** in `NoteModel`. Metadata available: `title`, `createdAt`, `updatedAt`, folder
  path via `parentUniqueId`, `favorite`, `associateDate`, `deviceInfo.deviceName`. Tags are sent
  if a later firmware or another record turns out to hold them.
- **Encrypted notebooks** (`encryption.encryptionType`): my call, not sent; shown as "locked, not
  sent" in the engram section.

## Stage 0: what the synced data holds (as first planned)

Unknown today: libreboox stores the notes app's uploads (`<uid>/note/…` in the `blob` table, files
under `<data_dir>/blobs/`) and reads `<uid>-NOTE_TREE` documents (`NoteModel`), but nothing parses
page content. Establish, on the owner's server with one test notebook (read-only, names and types
only):

1. The blob key layout per notebook and page (which keys are strokes, which resources, whether any
   is a rendered page image or thumbnail).
2. The stroke file format (zip? protobuf? the reader-annotation write-back code in
   `library/mirror.rs` may share it).
3. Where the tablet's recognized text lives, if it syncs at all.
4. The `NoteModel` fields: title, parent folder, tags, created/modified times, page list and order,
   page ids, status, and anything per page that changes when the page changes (revision, hash,
   modified time).
5. Inserted pictures, shapes, typed text, audio: how they are stored.

Outcome picks the page image source, in this order of preference:
1. a page image the notes app already uploads, if full resolution;
2. server-side rendering of strokes (plus page template/background where present) in libreboox;
3. rendering on the tablet by the companion, uploaded to libreboox.
And the hint text source: synced data, else the companion, else no hint (the design works without).

Anything needing the notes app's internals is done on the separate development machine.

Who runs it (my call): the owner runs a read-only inspection script (`docs/research/notes-inspect.sh`) on the server (key layouts,
sizes, file types, zip member names, `NoteModel` field names with value types; no titles, text or
stroke data) and the results are added to this document before planning. Known so far from the
code: keys `<uid>/note/<doc>/point/<name>` (`boox/oss.rs`) and `<uid>/note/pb/…`
(`boox/account.rs`), the latter suggesting protobuf. If no usable page image exists, the plan
splits here into the rendering branch Stage 0 picks.

## engram changes

### Keyed sources (new, generic)

A source can carry an outside key chosen by the client, unique per tenant, e.g.
`libreboox:note:<doc id>`. Routes under `/api/v1`, bearer token as today:

- `PUT /sources/{key}`: create or replace. Multipart: one `meta` JSON part and image parts.
  `meta` holds: `title`, `created_at`, `modified_at` (Unix seconds), `folder` (path as a list of
  names), `tags` (list), `origin` (client name, e.g. `libreboox`), and `pages`: ordered list of
  `{ page_id, fingerprint, hint? }`. An image part is named by `page_id` and sent only for pages whose
  fingerprint engram does not already hold for that key. If engram is missing an image it needs, it
  answers `409 { "need": [page_id…] }` and stores nothing; the client resends with those images.
  The answer names the source id and the status (`describing`, `ready`).
- `POST /sources/{key}/trash` and `POST /sources/{key}/restore`: the whole source, all its artifacts.
  Trash's automatic emptying applies as to anything else.
- `DELETE /sources/{key}`: deleted for good: corpus, attachments, artifacts, vectors, links
  (the existing `delete_corpus` path), not via Trash.
- `GET /sources/{key}`: status, page fingerprints held, so a client can resynchronise.
- `GET /sources?origin=…`: the keys a client holds there (a list in the contract's shape), for
  reconciliation.

Identical calls are idempotent. A replace while the previous one is still being read queues behind
it (only the latest content matters).

### Several images per source

`attachments` already allows many rows per corpus; the code reads only the first
(`store/attachments.rs`). A keyed source holds one attachment per page, with `page_id`, ordinal
and fingerprint. The source's `raw_text` is the page transcriptions in page order, each page a
delimited block, so line spans map to pages.

### Transcription per page

Each new or changed page is described on its own with `describe()`. Its context
(`describe_context`) carries the notebook's title, folder path, the page number and, when given,
the tablet's recognized text, introduced as a possibly wrong reading to check against the image,
never to copy blindly. A page whose fingerprint is unchanged keeps its transcription.
Without `[infer.vision]` the `PUT` is refused (`503`/`404`, following how other doors refuse a
missing model) and nothing is stored.

### Metadata

Stored in `corpora.metadata` under its own namespace (e.g. `source`): key, origin, title, folder
path, tags, created/modified times. The folder path and tags are offered to synthesis as context and
the tags are added to the artifacts' `tags`. The notebook's title is the `title_hint`.

### Replacement that keeps what was learned (page-by-page matching)

Each artifact of a keyed source records the page it came from (via its `corpus_span` over the
page blocks). On a replace:

- **Unchanged page** (same fingerprint): its artifacts are not touched, only re-anchored if the
  page moved.
- **Changed page**: segment and synthesize the new transcription of that page; match each new
  artifact to the most similar old artifact of the same page (shingles, as near-duplicate detection
  does; one-to-one, above a threshold). A matched pair keeps the old id and gets the new text as a
  new version (`artifact_versions`), as a person's edit does; `embed_rev` bumps, so links and pair
  verdicts are re-judged by the existing reopen rule. Unmatched new artifacts are created;
  unmatched old ones go to Trash.
- **Removed page**: its artifacts go to Trash; its attachment is dropped.
- **New page**: as a changed page with no old artifacts.
- Merged artifacts that drew on an artifact of a changed, removed or trashed page are dissolved
  (decision 1a above), including on a delete for good, so no text of a deleted notebook survives
  in a merge.
- Artifacts the owner edited (they have a version written by a person) or marked `protected`, and
  artifacts in engram's Trash by the owner's hand, are excluded from matching: left as they are,
  never matched, never restored.

This touches the schema's rule "a captured artifact's text is never rewritten in place"
(`schema.sql`, artifacts). A keyed replace is a versioned edit like a person's `PATCH`, not a
silent rewrite; the rule's comment is to be updated to say so.

Moments (reminders, dates) read from a changed page are read again; a reminder already done or
snoozed keeps that state where it matches (the existing held-moments mechanism in re-reads).

## libreboox changes

### Notebook details

`notes::run` keeps, per live or trashed notebook and folder, what the design needs: doc id, kind,
status (live, trashed), title, parent, tags, created/modified times, page list with per-page change
marker (from Stage 0), and the time libreboox last saw it change. Folder paths are resolved from
parents. Deleted-for-good documents are recorded as such until engram confirms the delete.

### Sender

A background job, running only while engram is set up (Integrations → AI, engram) and the sending
switch is on (my call: on by default once engram is set up, with an off switch in the engram
section; the owner can override).

Per notebook a state row: last fingerprints engram acknowledged, engram state (absent, live,
trashed), last attempt, failure reason (no secret, no title), next retry.

Each tick:
- **Live, changed, last change ≥ n minutes ago:** build pages (Stage 0 source), fingerprints, hints,
  meta; `PUT /sources/libreboox:note:<doc id>` with images only for changed pages; on `409 need`,
  resend with those.
- **Trashed on the tablet, live in engram:** `POST …/trash`.
- **Live again, trashed in engram:** a `PUT` (restores if engram still has it, else creates).
- **Deleted for good:** `DELETE …`; then forget the row.
- **engram answers that the key was removed there:** mark the notebook "removed in engram" and send
  nothing more for it.
- Failures retry with backoff; engram not answering pauses the job, as other engram calls report
  ("engram did not answer").

**Reconciliation (my call).** libreboox may lose track of a notebook engram holds (database
rebuilt, feed checkpoint reset, a tombstone purged before it was read). After a complete read of the
notes feed from the start, and only then, libreboox lists engram's `libreboox` keys and moves any key
it has no notebook for to engram's **trash**, never deletes it; it is restorable there. Never on a
partial or failed feed read.

n is a setting in the engram section (my call: default 10 minutes, at least 1).

On first enabling, every live notebook is queued (backfill), sent a few at a time so engram's
vision model is not flooded (pace left to the builder).

### Owner UI

The engram section (and the Notes row of the Integrations overview) shows: notebooks in engram,
waiting (with the quiet period), failing (count and the reason in plain words). No titles are
needed on the overview; the engram section may list failing notebooks by title.

### Companion (only if Stage 0 requires)

If pages must be rendered on the tablet, or the recognized text is only on the tablet, the companion
uploads per page: page id, fingerprint, image, recognized text, through an authenticated companion
route on libreboox. Otherwise no companion change.

## Constraints

- engram's API contract rules (`docs/api.md`): errors `{error}`, lists `{items,next}`, time in Unix
  seconds, no hrefs. The new routes follow them and are added to that document.
- libreboox's existing engram client conventions (`ai/engram.rs`): token as bearer, no redirects, no
  URL, title or text in errors and logs.
- engram's `content_hash UNIQUE` on corpora: a keyed source's hash must be updated on replace and
  must not collide with an unrelated capture of the same text (keyed sources are matched by key,
  not hash).
- The vision model is slow (answers in seconds to tens of seconds); everything here is
  background work, never in a tablet request.

## Testing (both projects' usual layers)

- engram: keyed-source API (create, replace, need-images, trash, restore, delete, idempotency);
  page matching (unchanged / edited / added / removed / reordered pages; links and versions survive
  an edit; unmatched old artifacts trashed); hint reaches `describe` context; moments state kept.
  Fake vision model as in `infer/fake.rs`.
- libreboox: sender against a fake engram (quiet period, trash/restore/delete, backoff, 409 resend,
  backfill pacing); notebook details from `NoteModel` fixtures taken in Stage 0.
- A tablet checklist in `docs/qualification/` like the engram checklist: write, wait, find it in
  engram; edit, check a link survived; trash, restore, delete; a handwritten reminder reaches the
  BOOX calendar.

## Left to the builder

- Exact route and field names, the matching threshold, the fingerprint function, backfill pacing,
  the retry schedule.
- Page image format and resolution (within engram's image limits).
- Whether page rendering (if needed) lives in libreboox or a small crate.
- Segmenting a keyed source at page boundaries so every artifact belongs to one page; skipping
  near-duplicate parking for keyed sources; keeping the trashed-by-key marker apart from other
  trashing; limits for very large notebooks.
