# Changelog

All notable changes are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions are CalVer `YYYY.M.N`.

## [Unreleased]

## [2026.12.30] - 2026-12-30

### Changed

- **Sharing**: the bitvault address is marked as optional and corrected when you save: a missing `https://` is added, a pasted page is cut to the start page, and a redirect on the same host is followed.

### Fixed

- **Sharing**: "bitvault did not answer" named no cause. The message now stays on the page and tells apart a name that does not exist, a refused connection, a timeout, a certificate that is not accepted, and a server that is not a bitvault.
- Companion 0.5.4 (bundled): names that exist only on your own network open with the BOOX filter on. The filter passes on the Wi-Fi's search domain and looks names up as Android does without it. Not confirmed on a tablet yet.

## [2026.12.29] - 2026-12-27

### Fixed

- **Dictation** hears quiet speech. Speech far below the usual recording level was taken for silence, so words or whole sentences were missing.
- **Dictation** with a Whisper model no longer splits words ("Masch inen").
- **Dictation** answers the connection's keepalive while it waits for the last text, so a slow model no longer costs the text in a client that checks for it.

## [2026.12.28] - 2026-12-27

### Added

- **Dictation**: the microphone key of the BOOX keyboard works with your **Transcription** model. The tablet streams the microphone to libreboox and gets the text back while you speak; no third party is involved. It needs nothing but the model, chosen under **Integrations**, **AI**; pick your language on the tablet, which starts with English. Built from the vendor code and the speech engine's public protocol; not confirmed on a tablet yet. See the guide, section 13.
- **Page OCR** (**Integrations**, **AI**, **Page OCR**): online recognition in the tablet's reader is answered by Tesseract on your server. Install Tesseract with the languages of your books, tick them, and Save; until then it stays off. No AI endpoint is involved, pages go to no other service, and each image is deleted once it is read. Built from the vendor code; not confirmed on a tablet yet. See the guide, section 13.
- **Sharing by QR code from NeoReader** (a screenshot, or a PDF exported from Markdown): the file goes to your libreboox and the code opens it on any phone that reaches libreboox, for 24 hours and without a sign-in. Then it is deleted. With the address of a [bitvault](https://github.com/overcuriousity/bitvault) under Integrations → Sharing, the file becomes a paste there instead, so libreboox itself need not be reachable from outside. Built from the vendor code; not confirmed on a tablet yet. See the guide, section 16.
- **Send to tablet** (**Integrations**): files you upload there appear in BooxDrop on the tablet, which downloads them by itself on the first day and on a tap later. BooxDrop's search and delete work too. Built from the vendor code; not confirmed on a tablet yet. See the guide, section 17.

### Changed

- **Translation**: with a translation (or chat) model set up, the tablet offers ONYX, the engine libreboox answers, as its only one. Until now it also offered Bing, preselected unless the tablet's language is Chinese, and Bing never worked. Not confirmed on a tablet yet.

## [2026.12.27] - 2026-12-24

### Removed

- **The engram integration** (**Integrations, AI**, **engram**), because it did not work reliably. At the first start after the update libreboox deletes the stored API token and engram's address, and drops the prompts engram answered or kept text with (**Ask engram**, **Keep to engram** and your own of these kinds); their chips go after the tablet's refresh. Your other prompts stay: `{notes}` is no longer a placeholder, and where a template still holds it, it fills in nothing, so you may want to reword such a prompt. The same happens to a restored older backup. Revoke the token in engram's Settings if nothing else uses it.

## [2026.12.26] - 2026-12-20

### Changed
- The engram starter prompt **Ask my notes** is now **Ask engram**: "my notes" read as the tablet's own notes. Only a new set-up gets the new name; an existing one can be renamed like any prompt.

## [2026.12.25] - 2026-12-19

### Added

- **engram (optional).** At the bottom of **Integrations**, **AI**, a folded **engram** entry takes your engram's address and an API token; until then nothing else mentions it. Once set up, `{notes}` in any template fills in excerpts from your notes (the tablet is refused an answer when engram cannot be searched), and an own prompt can be answered by engram from your notes or keep the text (a highlight with its book and author) in engram, listing related notes. Neither uses the chat model. The first set-up adds two such prompts, **Ask my notes** and **Keep to engram**; removing engram removes every prompt it answers, with Undo.

### Changed

- **Integrations, AI, Prompts**: an own chat prompt is also picked by its title at the start of the message. The tablet's chips only type their title, so until now a chip's prompt was never used.
- **Integrations, AI, Prompts**: **Add a prompt** is now two short forms. **Add a chat suggestion** takes a title and a template; the name follows from the title, and the tablet lists it under a new chat. **Answer a tablet action** offers the actions an own prompt can answer, the reader's For example and Deep analysis and the reading assistant, plus any seen from the tablet, so no scene or name has to be known. In both, **Add prompt** sits right under the template, before the preview.

## [2026.12.24] - 2026-12-19

### Fixed

- Check connections was hard to read: the hosts the cluster entry replaces (main API, content host and Send2Boox, sync, shop, log upload) are now in the `libreboox` group of the `probe` answer, so the companion lists them under **Sent to libreboox**, by service, instead of under **Not filtered (accepted)**. `data.boox.com` and `en-data.boox.com` stay accepted, because handwriting recognition calls them directly. Each accepted reason (`why`) is now a short sentence, shown once for all its hosts by companion 0.5.3. One of your own entries answered with libreboox's address stays in the `custom` group.

## [2026.12.23] - 2026-12-19

### Added

- Check connections says why each accepted host is not blocked: every host line in the companion's "Not filtered (accepted)" group carries a new field `why` in the `probe` answer, a short reason in plain words (the cluster entry already sends that service to libreboox, or accepted on purpose; what BOOX can see; how to block it anyway). Companion 0.5.2 shows it under each host; older companions ignore it.

## [2026.12.22] - 2026-12-19

### Fixed

- The companion's filter could not be found on the tablet: the stock switch on **Check connections** was nearly invisible on e-ink, and the home screen said nothing once the one-time hint was gone. Companion 0.5.1 (bundled) shows a **BOOX filter** panel on its home screen whenever the tablet is enrolled: the state in words and one button, **Turn BOOX filter on** / **Turn BOOX filter off** (**Allow and turn on** when Android's permission is missing); the same panel is on **Check connections**. "N hosts blocked" only while the filter is on, "N hosts on the list" otherwise. Guide section 10 and **Integrations, Tablet** name the button.

## [2026.12.21] - 2026-12-19

### Added

- Block BOOX hosts with the companion's own DNS filter (companion 0.5.0, bundled): a switch in the companion, off after setup, blocks libreboox's block list and your own entries. **Integrations, Tablet**, **Your blocked hosts**: one host per line, each blocks the name and its subdomains; `*.` is accepted; IP addresses and this server's own host are refused; the entries are private and not in `/blocklist.txt`. The filter pauses while another VPN (WireGuard) is active, resumes by itself, and **Unenroll** switches it off. New companion route `GET /api/v1/companion/filter` (block list and custom entries). Guide section 10.
- Check connections measures your own entries too, and the report carries each line's group, a verdict and the problems by name, for the companion's new overview.

### Changed

- USB setup also allows the companion's VPN (`appops ... ACTIVATE_VPN allow`), so the filter starts without a consent dialog. It does not start the filter. Run USB setup again on tablets set up earlier, or accept Android's one-time dialog.
- Guide section 10: the companion's filter replaces the advice to install a blocker of your choice, and the "always-on VPN" advice is gone (the companion's filter must not be always-on: another VPN app could not start). `/blocklist.txt` and `/blocklist-hosts.txt` stay for other blockers. libreboox still runs no DNS service.

## [2026.12.20] - 2026-12-18

### Added

- Backup and restore from the web interface: **Backup** offers **Download backup**, one .tar file with the books, notes, templates, settings (AI keys and WebDAV passwords included) and the synced documents, and **Restore**, which checks an uploaded backup, shows what it holds and, once `restore` is typed, replaces the server's data and restarts libreboox. The sign-in and the tablets' pairing are not part of it: set the tablet up again afterwards. The tablet gets 503 while the synced documents are replaced; a failed restore leaves the server as it was and the Backup page shows why. Guide section 12.
- nginx template: a `location /backup/` block with 3 h timeouts and no buffering, for the backup download and the restore upload. **Existing installs:** the installer does not change nginx's configuration; copy the block from the updated template (`/usr/local/share/libreboox/nginx.conf`) into your server block and reload nginx (guide section 3). Without it a large backup or restore stops after 60 seconds.

## [2026.12.19] - 2026-12-15

### Fixed

- AI chat and reading assistant: earlier answers in a conversation now reach the model. The tablet sends the history with the role `ai` for answers (and, in the reading assistant, each message as text parts); libreboox took only `assistant` and plain text, so the model saw the earlier questions but never its own answers.
- AI chat: the prompt suggestions under "Was ich tun kann" showed no text. The tablet reads each prompt as `key` and `desc`; libreboox sent `name` and `title`.

## [2026.12.18] - 2026-12-15

### Fixed

- Translation: the tablet's ONYX translation never reached libreboox. Before translating, the tablet checks its quota for the engine (`userPowers/useinfo`, tag `FY`, target `feishuFY`); libreboox answered with target `FY`, so the tablet found no quota and stopped without a request. It now answers with target `feishuFY`.
- Book summary: the settings document the tablet reads (`aliyunAI` in Sync Gateway) now carries its `content` in the tablet's cloud-config format. The tablet decrypts every such `content` before reading it (found in the vendor code), so the plain JSON libreboox wrote made its lookup fail and the summary could never reach libreboox. The format carries its own key: it hides nothing, the tablet just requires it.

## [2026.12.17] - 2026-12-15

### Changed

- A book deleted on the tablet is kept while it is in the tablet's trash (owner decision 2026-12-15, as the BOOX cloud does): **Delete** in the tablet's Library only moves a book to the Library's trash there, and a restore downloads it again from the cloud. libreboox keeps the book with its handwriting, notes and reading progress, lists it in **Browse books** as "In the tablet's trash", and counts it in the Books line ("1 in the tablet's trash"). It is deleted on libreboox when it is deleted for good on the tablet (**Delete permanently** in the trash), or with **Delete** here. Before, the move to the trash already deleted it, and a restored book could not be opened. The same holds for books the tablet uploaded itself.

### Fixed

- Tests: the stand-in Sync Gateway answers 404 for a deleted document, as Sync Gateway does.

## [2026.12.16] - 2026-12-15

### Changed

- Bundles libreboox Companion 0.4.1: a server-address update that failed no longer makes every USB setup ask for **Unenroll** again, and its messages point only at **Unenroll** and USB setup. Update the tablet with Set up tablet, **Update the companion**.
- **Browse books**, **Delete**: the book leaves the list at once and is deleted right after the 6-second **Undo** of its notice, without waiting for the next minute's check. There is no "Deleting…" row with its own Undo any more. When Sync Gateway is not answering, the Books line says "Waiting to delete books." with the reason (also without a WebDAV account) and the deletion is tried again every minute.
- **Delete** on a book shown "Not added: record already used on the tablet" deletes libreboox's copy and leaves the tablet's record alone. Before, it said "Deleted" and the book came back. The same holds for a folder removed with its books.
- **Deleted (n)** forgets an entry once no listed folder holds its file, after a check that read every folder completely.
- A folder card names the files whose book was deleted ("1 deleted (see Browse books, Deleted)").
- USB setup: only the companion's own PowerSync refusals get the "PowerSync is installed" hint; other failures whose key contains "powersync" get the general one.

### Fixed

- **Browse books** says "1 book", "1 book matches" and "1 deleted book", and a search in **Deleted** that finds nothing says "No deleted book matches."
- **Remove folder, keep books** says the books stay "until deleted one by one".
- docs/endpoints.md named the companion's removed **Return**; it is **Unenroll**.

### Removed

- `GET /api/v1/companion/status` (no companion since 0.3.0 calls it), the alias `/integrations/library/browse` of the folder picker, the `hide` column of waiting book removals, and code no route used any more.

## [2026.12.15] - 2026-12-14

### Changed

- A book deleted on the tablet is deleted on libreboox too (owner decision 2026-12-14): at the next minute's check libreboox deletes its copy and the book's handwriting, notes and reading progress. A book the tablet uploaded itself and then deleted loses its files on libreboox as well. Books deleted on the tablet under an earlier version are deleted at the first check after the update.
- **Browse books** has one **Delete** (with Undo) for every book except those the tablet uploaded, in place of **Remove** and **Hide…**. It does what a deletion on the tablet does. A deleted book that a listed WebDAV folder holds is listed under **Deleted (n)** (which replaces **Hidden (n)**; hidden books are listed there), so no check brings it back; **Publish again** downloads it from WebDAV again and publishes it as a new book. Nothing is deleted on WebDAV.
- **Add folders** is a folder view: a row per folder with a folder icon, a click on the row opens the folder and the box at its left ticks it, the path starts at the account with a house icon, an empty folder says "No subfolders here.", and the ticked folders show as one line of chips under the list.

### Removed

- **Hide…**, **Hidden (n)** and **Show**, and the "Deleted on the tablet" state with its **Publish again** from libreboox's copy.

### Fixed

- An upload (a template, for example) could fail with "libreboox could not store the file." when libreboox wrote something else at the same moment. Every write now waits for the others instead.
- **Add folders**: **Open ›**, the path, a tick and **×** in the picker no longer close the dialog. Each swaps the picker's content, and htmx then reported the request a second time from the dialog, which oc-kit closed.

## [2026.12.14] - 2026-12-14

### Fixed

- A passkey on a security key (e.g. a YubiKey) can sign in: new passkeys must be stored on the key or in a password manager (a YubiKey asks for its PIN, or to set one), and a key that cannot store one is refused when it is added. Passkeys added before this release show a note on Account: remove them and add them again. (oc-kit 2026.12.2)
- `check-deploy.sh https://<host>`: the 8 MiB upload check goes to the blob store (with an OSS-style header, which libreboox refuses with 403). 2026.12.13 sent it to an ordinary path, where libreboox itself caps the body, so a correct nginx was reported as 413.

### Security

- With oc-kit 2026.12.2 come its dependency updates (jsonwebtoken 12 with ed25519-dalek 3 and curve25519-dalek 5, pem 4, toml 1.x); the cargo-deny exceptions for RUSTSEC-2026-0387 (crypto-bigint 0.5) and RUSTSEC-2026-0620 (curve25519-dalek 4) are gone.

## [2026.12.13] - 2026-12-14

### Added

- `check-deploy.sh https://<host>` sends an 8 MiB upload and fails when nginx refuses it (413): without `client_max_body_size 0` the tablet cannot upload note pages, thumbnails or books over 1 MB, and its library shows a sync error.

### Fixed

- Integrations, **Notes**: libreboox counted notebooks in the wrong Sync Gateway channel (`<uid>-NOTE`) and showed 0; the notes app syncs them in `<uid>-NOTE_TREE`. The count is read again from the start.
- The Integrations overview says "1 book" and "1 WebDAV folder".
- Check connections on the tablet: the "How" lines no longer show backticks around config keys and variables (the web page shows them as code).

## [2026.12.12] - 2026-12-14

### Added

- Book and template uploads show their progress under the upload box: a bar with the percent and "Uploading n files…", then "Sent n files; checking them…" until the answer. The box takes no new files meanwhile, and an upload that does not finish says so.
- **Integrations**: a **Notes** row shows how many notebooks libreboox holds in Sync Gateway (and the size of the notes' files) and how many each tablet's companion counted, with the time of that count: "6 notebooks on libreboox (12.4 MiB) · tablet "Go 10.3": 6 notebooks (as of 14:02 UTC)". It warns "not all notes have synced yet" when a tablet has counted more notebooks than libreboox holds for over an hour, and says so when Sync Gateway cannot be read. Notebooks in the notes app's trash do not count. A cue, not a notes browser: only numbers are kept.
- `POST /api/v1/companion/notes`: the companion's count of notebooks and folders (numbers only), stored per device.
- A book the tablet deleted from its cloud library is marked "Deleted on the tablet" in the list, with **Publish again** (it comes back as a new book, under a new id); libreboox never publishes it again on its own, and uploading the same bytes says so.
- Books a tablet uploaded are recognised by content (SHA-256 of libreboox's copy) and by the BOOX fingerprint: uploading or importing the same bytes reports a duplicate, and the same book uploaded by two tablets is listed once.
- libreboox remembers the ids of the Library records it wrote, so a record the tablet rewrote without the `librebooxBook` field is still its own: not listed twice, and Remove and Hide still work.
- **Remove folder, keep books** has **Undo** (10 seconds): the folder is listed again where it was, with its files and books as before.
- **Integrations, AI**, **Jobs**: meeting minutes, book summaries and transcriptions, which run one at a time. Each waiting or running job and the last 20 show their state, when they were asked, started and finished, what a waiting job waits behind, and why a failed one failed. The list updates by itself.
- **Integrations, AI**: **Remove key** on an endpoint, with Undo.

### Changed

- Bundles libreboox Companion 0.4.0: recovery after a failed or removed setup (Unenroll, then USB setup), messages that no longer point at removed screens, the notes count, and an e-paper layout; the app is called "libreboox" on the tablet. Update the tablet with Set up tablet, **Update the companion**.
- One verb for taking things away, always with **Undo**: Templates **Delete** is **Remove** (removed templates still stay under **Removed (n)** for 30 days, with **Restore**); Devices **Revoke** is **Remove**, the page says that the tablet loses access at once, and the status reads "Removed"; AI capture **Delete files** is **Remove files**.
- Every form on the owner pages turns its button off while it waits for the answer (with a spinner after 400 ms), so it is not sent twice.
- Status in plain words: **Sync service (Sync Gateway)** is "Reachable" or "Not reachable." with "Check that sync-gateway is running", and **Sync database** is "Set up for libreboox" or says what is wrong (it said "Gateway admin", "Database configured", "Yes" and "No.").
- **Integrations, Tablet** shows config keys and environment variables as code instead of in backticks, and says once what the cluster entry is.
- **Integrations, Library**: the page shows a short Books line ("12 books · 2 from the tablet · 1 hidden"), the upload and **Browse books**; the list itself (search, Hidden, pages, Download, Remove, Hide, Undo, Publish again, Show) is in the **Books** dialog, which keeps its search, page and view through every action and upload. The WebDAV import follows right below.
- A book can have several sources ("folder wins"): removing a folder with its books takes every book no listed folder still holds, uploaded or not. **Remove** on an uploaded book a listed folder also holds only drops the upload and says so; the list offers **Hide** for books in listed folders and **Remove** for the rest, and both routes check this on the server. Uploading the bytes of a WebDAV book gives it an upload source.
- **Remove folder, keep books** forgets the folder's files: its books stay in the library until removed one by one, and a later removal of a parent folder no longer takes them.
- **Hide…** asks first and says what it does: the book leaves the tablet's Library, its handwriting, notes and reading progress are deleted on this server, and **Show** brings it back as a new book.
- Undo of a Remove or Hide works as long as the minute tick has not started it (the notice pauses while hovered). A waiting Remove or Hide shows **Undo** in the list too.
- **Show** says "Checking now; it comes back as a new book."
- A file over 512 MiB is refused in the browser before anything is sent, with its name.
- A WebDAV file whose content changes replaces its book: the new content is published and the old book leaves the tablet (with its reading progress and annotations) within a minute, unless another listed file or an upload still holds the old content. A file deleted, moved or renamed upstream is forgotten after a complete listing of its folder (never after a partial one), and its book goes the same way when nothing else holds it. A moved or renamed file with the same size and ETag is not downloaded again.
- Each folder card shows its books and what was skipped there, with names ("Skipped: 2 larger than 512 MiB (a.pdf, b.pdf)"), and which limit stopped a listing ("Stopped at 10 000 files.", "Stopped at 10 000 folders.", "Stopped at 10 levels of subfolders."). The global "Skipped WebDAV files" line is gone.
- Removals, the tablet's books and uploads no longer wait for a running check: the check takes its lock per file. An upload is published at once.
- Adding folders, and turning **Include subfolders** on, starts a check at once. **Include subfolders** and an account's **Test** say what they did; a refused account **Remove** is shown in the account's dialog; a refused **Add n folders** keeps the picker's ticks. "Add 1 folder" is singular; a folder that cannot be listed cannot be ticked. The interval button reads **Change interval**. The Add account dialog opens empty each time.
- The Library status line polls every 3 s while checking or removing (30 s while removals wait for Sync Gateway), answers "nothing changed" without redrawing, and reloads the books list only when books changed. "Sync Gateway is not answering" reads "The sync service (Sync Gateway) is not answering; removals wait until it is back."
- **Integrations, AI**: each form answers only its own part (an endpoint's row, the feature models, the tablet models, a prompt's row), so unsaved edits elsewhere on the page stay. Parts that depend on a change follow it (the model dropdowns when an endpoint's model list changed).
- **Add endpoint** and **Change key** disable their buttons and say "Checking the endpoint…" while libreboox asks the endpoint for its models.
- **Change key** with an empty field changes nothing; it used to delete the key. **Remove key** does that now.
- **Models on the tablet** says when the chat model is Off (the tablet's chat then answers "not set up" whatever model is picked) and **Add a model** is off until a chat model is chosen.
- The Integrations overview shows the AI as "Needs a model" instead of "Working" while no feature has a model.
- An AI endpoint answering HTTP 429 now gives the tablet "The AI endpoint is rate-limiting; try again later." instead of "The AI endpoint refused the request." (code `100008` as before).
- A failed meeting-minutes or transcription job sends its reason to the tablet in the answer's `message` (their answers have no other field for it); a failed book summary also fills `message`, besides `errorMessage`. Whether the tablet shows it is on the tablet checklist.
- AI capture files are deleted when capture ends: **Turn off** deletes them (Undo puts them back and turns capture on again until it would have ended), and so does the end of the 24 hours (checked every minute and at start). Files left from an earlier capture are deleted at the first start. The Capture section says what the files hold (prompts, answers, book text) and that they are deleted.
- The capture banner shows the end with its date (UTC), says when capture is full and nothing more is written, and changes or goes by itself when capture fills up or ends.
- The companion's app is named "libreboox" on the tablet: setup hints, both setup runners, the Tablet pages and the guide tell you to open "the libreboox app on the tablet (the companion)" instead of "libreboox Companion".
- The companion's measurement (**Check connections**) is no longer refused as a whole for one odd value: hosts and settings libreboox did not ask for and addresses that are not IP addresses are dropped, an IPv6 zone (`%wlan0`) is cut off, control characters become spaces, and a long cluster entry keeps the fields libreboox judges.
- The bundle's `nginx.conf` serves `/.well-known/acme-challenge/` on port 80 (from `/var/www/acme`) and redirects only the rest, so Let's Encrypt's http-01 renewals work. The guide's section 3 says the certificate must be publicly trusted and how to get one with certbot.
- The installer's summary says to set up nginx first and to sign in once nginx serves the address.
- README and the guide start with the order of the install: DNS name, certificate, nginx, installer (with Sync Gateway), check, sign-in, tablet. The guide's section 4 says how to run `check-deploy.sh` from another machine, and docs/endpoints.md lists the AI error sentences and where a failed job's poll carries its reason.
- The guide and the tablet checklist name the page **Integrations, AI** (it said "AI endpoints").

### Fixed

- Set up tablet, command line: a new setup code no longer ends the earlier ones, so several tablets can be set up at the same time (up to 10 open codes per owner, each valid 30 minutes).
- Devices, **USB setup**: shows "Set up over USB" only for a setup that finished, with its finish time; a run that did not finish says so ("Setup not finished", or "a later run … did not finish"). The companion version is noted when the companion answers right after its install, so it is right also when connecting was skipped.
- **Integrations, Tablet** and **Tablet apps** link "USB setup" to Set up tablet; Tablet apps' breadcrumb is Integrations › Tablet › Tablet apps, and Set up tablet leads back to Devices. The command-line section of Set up tablet no longer tells you to use the command line instead.
- Set up tablet: when the companion refuses to connect because of a leftover state, setup says to press **Unenroll** in the companion and run setup again (also when libreboox no longer knows the tablet); when PowerSync is installed it says to uninstall it. The check step finds PowerSync under both package names, also when it is disabled. Connecting may take up to 3 minutes (was 1).
- Set up tablet: hints no longer point at uploads under Tablet apps (update libreboox for a newer companion) or at PowerSync's Return; the browser runner checks the step list's version and mode like the script; the script no longer says the tablet restarts when the restart command failed, and its messages no longer claim that steps already done are skipped.
- Set up tablet: the wait after the restart no longer runs out although the tablet is back. The companion signs in while it connects, before the restart, and the BOOX apps then keep using that sign-in; any request the tablet makes with it after setup now counts (libreboox notes when a device was last seen, at most every 30 seconds).
- **Turn off** in the capture banner on a page other than AI no longer answers an out-of-band swap for the AI page's Capture section, which that page does not have.
- A failed book summary's `errorCode` no longer depends on the wording of its message: libreboox stores why a job failed (not set up, endpoint, other) with the job.
- Removing a book no longer overwrites a change the tablet made to its record at the same moment (the write is conditional on the revision read, and retried).
- Two adds of the same bytes at the same time give one book and a "same content" report instead of an error.
- A file stored for a new book whose journal row never came (a crash in between) is deleted at start and hourly; only keys libreboox noted itself, never the tablet's.
- Requests: a filter with no rows says "No requests match this filter." instead of "Nothing recorded yet."

### Removed

- Devices: the Account column. It showed libreboox's internal per-device account id, which means nothing to the owner.
- Manual enrollment: **New enrollment code** on the Devices page and `libreboox enroll-code`. USB setup (Devices, **Set up tablet**) is the way to connect a tablet; companion 0.3.0 has no form for a code anyway. The guide's section 11 now lists the steps for a firmware update.

## [2026.12.11] - 2026-12-14

### Changed

- Bundles libreboox Companion 0.3.0. It is down to three things: its status, **Check connections** (now with the block list, to copy or save) and **Unenroll**. Update the tablet with Set up tablet, **Update the companion**.
- The block list is minimal and for a blocker on the tablet: 39 hosts. The hosts the cluster entry sends to libreboox are no longer listed (Check connections shows them for information), and neither are BOOX's time server and connectivity check (`ntp1.boox.com`, `ntp2.boox.com`, `en-ntp.boox.com`, `en-rom.boox.com`, `boox.com`): the BOOX launcher writes both settings back on every start, and they show BOOX only the IP address and when the tablet goes online, which is accepted. New after an audit of the Go 10.3's apps (firmware 4.3.1): the BOOX launcher's own connectivity check (BOOX, Huawei and Xiaomi addresses), more hosts of the ByteDance speech SDK, and Baidu's speech recognition with its statistics. Google's addresses stay off the list. The header names no IP addresses and no network-wide blocking.
- The guide (section 10) separates two levels: own cloud (libreboox and the companion, nothing more on the tablet) and locked down (a blocker on the tablet with the block list), and says what still leaves the tablet at the first level.
- endpoints.md: handwriting recognition's licence check and activation go to `en-data.boox.com` directly, not through the cluster entry, and only after the user turns recognition on; no BOOX account is involved. Accepted as the user's decision.

### Removed

- **Integrations, Tablet**: the **Time server** and **Connectivity check** fields, the `settings` the enrollment profile carried, and `/generate_204`. The tablet keeps BOOX's values. Saved values are deleted at start; `check-deploy.sh` no longer checks `/generate_204`.
- USB **Undo**, and the setup record behind it (the before values on libreboox and the copy on the tablet). The way back is the companion's **Unenroll**, then uninstalling it; re-enable the BOOX shop and app store by hand if wanted. libreboox keeps only the companion's version and when setup last finished, shown on the Devices page; existing records are migrated to that. The setup step list format is version 2: a `libreboox-setup.sh` downloaded before refuses it, so download it again from Set up tablet.

## [2026.12.10] - 2026-12-14

### Added

- **Integrations, Tablet**, **Measured on the tablet**: what the companion measured on each tablet (**Troubleshooting**, **Check connections**, in a companion that has it) against what libreboox expects, row by row: the cluster entry fields, the NTP, captive-portal and Private DNS settings, and for every BOOX and third-party host whether it is blocked, points at libreboox or is reachable (DNS lookup and a connection to port 443, nothing sent). One table, a line per item with Via (cluster entry, block list, Android setting), Expected, Measured and State; each area names where it is set (config key, environment variable, web setting, block list). **Features through libreboox** lists what the tablet reaches through the cluster entry and how libreboox answers it now (AI features with their model or "Off", OCR and live dictation not served yet).

### Changed

- Bundles libreboox Companion 0.2.0, which adds **Troubleshooting**, **Check connections** on the tablet (the measurement **Measured on the tablet** shows). Update the tablet with Set up tablet, **Update the companion**.
- **Integrations, AI, Prompts** shows what every request is answered with: the built-in prompts (Reading, Writing, Asking, Document) with their text and a preview of what is sent, each changeable and resettable (with Undo); the fixed prompts for translation, book summary and minutes; and **Seen from the tablet**, the prompt names and chat types the tablet sent and the prompt each gets. Own prompts show their template and preview and have **Edit**; **Add a prompt** no longer replaces a prompt of the same name. Previews update as you type.
- The reading assistant uses the current reading prompt for every question. It no longer uses the tablet's stored copy of it (`SystemInfo`), so a changed prompt applies to books opened before.

### Fixed

- AI answers no longer mention "about 100000 words". The tablet echoed a placeholder word count back with every chat and reading request, and libreboox turned it into a length instruction for the model; it no longer adds one. Prompts can still use `{words}`.

## [2026.12.9] - 2026-12-13

### Added

- libreboox is the tablet's cloud library without any other server. **Integrations, Library** lists every book, newest first, 50 a page, with a search field that filters as you type (any part of the title or file name). **Upload books** takes EPUB and PDF files (at most 512 MiB each; each file is reported on its own, a duplicate names the book that has its bytes); they reach every tablet signed in to this libreboox. Books the tablet uploads to its cloud library show as "From the tablet" (Download only for now). Each book has **Download**; an uploaded book has **Remove**, a book from a WebDAV folder **Hide** (it stays away from every folder until shown again under **Hidden (n)**), both with **Undo**.
- **Integrations, Templates**: templates are uploads (PDF or PNG, at most 64 MiB each) with **Preview**, **Download** and **Delete** (restorable under **Deleted (n)** for 30 days); uploading a file with the same name replaces it, with **Undo**.
- **Integrations** is an overview with one line per area (Library, Templates, AI, Tablet), each a page of its own with a breadcrumb back. The tablet's time server, connectivity check, Tablet apps and the block list are under **Tablet**.
- The folder picker (**Add folders**) shows one level at a time with the path above it; ticks stay while moving between folders and accounts and collect under **Selected (n)**; one **Include subfolders** applies to every folder added. Folders and WebDAV accounts open an **Edit** dialog.

### Removed

- Write-back. Folders that wrote annotations into PDFs are read only now; files already written keep their annotations. To keep an annotated PDF elsewhere, share it from the tablet (for example to KDE Connect). WebDAV is only ever read (PROPFIND and GET).
- Template sources. A folder or WebDAV source set before is dropped; upload the templates again.

### Changed

- **Integrations, AI endpoints**: **Models per feature** and **Models on the tablet** each say what they are for: the first answers the features without a model picker on the tablet (and the tablet's chat while no tablet model is listed), the second fills the model picker of the tablet's AI chat, which needs a chat model set.
- Owner pages: sections are spaced apart, empty notes ("None yet.") no longer leave large gaps, open folds space their content like a form, a status badge sits on the line of the text next to it, and the disclaimer lines up with the page column. Capture explains itself first, then shows its state and files.
- **Integrations, AI** shows the endpoints' state as the same badge as the AI page.
- New icon: the logo in white on a blue tile, readable on light and dark browser tabs. Owner pages and the sign-in page link it.

## [2026.12.8] - 2026-12-13

### Fixed

- The tablet's AI assistant turned every question down with "Insufficient remaining quota": the tablet asks for the prompt list without a sign-in token, libreboox refused it, and the tablet then had no permission to use the AI. The prompt list is now answered without a token, like the model list (it holds only the prompts' names and titles).
- Anthropic as an AI endpoint (`https://api.anthropic.com/v1`): listing its models sends the `anthropic-version` header Anthropic requires, so **Refresh** no longer fails and the model dropdowns fill. A models list sent in pages (`has_more`, `last_id`) is read to the end, so models past the first page show up too.

## [2026.12.7] - 2026-12-13

### Added

- **Integrations, Library** has a folder picker (**Choose folders**): browse the WebDAV account's folders and tick the ones to add, each with Include subfolders and a mode, **Read only** (the default) or **Annotations go into the file**. A WebDAV account can be added there too. The picker only browses; it creates no folders.
- Write-back: in a library folder set to write back, handwriting from the tablet is written into the PDF on WebDAV, in place, after 3 quiet minutes (checked every minute). Each pen or marker stroke becomes an ink annotation drawn onto libreboox's stored original, appended as an update: the original's bytes, including a signature's signed range, stay unchanged at the start of the file (a PDF certified to forbid changes or annotations shows its certification as broken; a rare file with bytes before its `%PDF-` header is rewritten whole, and a signature in it does not survive). libreboox sends `PUT` only to that PDF's path, always with `If-Match`; a file changed on the server is never overwritten with the old version ("Changed on the WebDAV server, not written back.") and is added as a new book, whose handwriting is then written into it; a server that gives no ETag, or only weak ones, is never written. A write the server refuses (403) is tried again only when the handwriting changes; other failed uploads after 1, 5 and 15 minutes, then every hour. EPUBs and read-only folders are never written. A write replaces the file on the server (Nextcloud usually keeps versions). The Library status shows each folder's mode and, per book, "Written back <time>", "Changed on the WebDAV server, not written back." or "Could not write: <reason>", with the counts of strokes not drawn (side notes, typed text or shapes, strokes on no page). Encrypted PDFs cannot be drawn on. Guide section 14, `docs/qualification/phase3c-library-checklist.md`.
- Removing a library folder offers **Remove folder and its books**: its books leave the tablet's Library (their annotations are deleted too) unless a folder still listed holds them, at the next minute's check; a book whose tablet record libreboox did not publish stays, and so does libreboox's copy of it. Nothing is deleted on the WebDAV server; files in a write-back folder keep the annotations already written into them. **Remove folder, keep books** works as before. While books are being removed the status says so, and, when a step fails and the removal waits for the next minute, says why (Sync Gateway not answering, or another step failing).

### Changed

- **Integrations, AI endpoints** takes several endpoints (address, key, optional name). Each lists its models, and every model, per feature and on the tablet, is chosen from a dropdown grouped by endpoint. **Refresh** replaces Test connection. The 2026.12.6 endpoint, key and models carry over unchanged; the AI settings are saved in the new form, so going back to 2026.12.6 shows its AI settings as defaults. The old key row stays until that endpoint's key is changed or removed, or the endpoint is removed.

## [2026.12.6] - 2026-12-13

### Added

- Books from WebDAV folders appear in the BOOX cloud library (guide section 14). **Integrations, Library** takes folders (each with **Include subfolders**, off by default: 10 levels, 10 000 books, hidden names skipped) and a check interval (5 to 1440 minutes, default 30), with **Check now**. EPUB and PDF only, up to 512 MiB, one way (nothing is written to WebDAV), identical content added once, changed content is a new book, removed files leave their books. The tablet still has to confirm it (`docs/qualification/phase3c-library-checklist.md`).

### Changed

- The web interface says WebDAV instead of Nextcloud (any WebDAV server works; Nextcloud is only an example address), the routes are `/integrations/webdav*`, and the password field no longer says "app password" (an app password is still the better choice where offered). Stored accounts, passwords and the template source keep working unchanged.

## [2026.12.5] - 2026-12-13

### Added

- AI on the owner's OpenAI-compatible endpoint (guide section 13): chat, reading assistant, translation (Volcengine provider), conversations, the tablet's model and prompt lists, book summary (EPUB, PDF, TXT), meeting minutes, transcription of recordings. **Integrations, AI endpoint** sets the address, key, a model per feature, the tablet's models and own prompts, with Test connection. Nothing calls out until an endpoint is set; a feature without a model answers "AI is not set up in libreboox." Jobs, books and transcripts are kept 7 days. Shapes are still to be confirmed on the tablet (`docs/qualification/phase3-ai-checklist.md`).
- AI capture mode: records the tablet's AI requests and answers for at most 24 hours (owner-only files, secrets removed, 64 MiB at most), with a banner on every owner page while on.

## [2026.12.4] - 2026-12-13

### Added

- Account changes the username and the password, each with the current password. A new password has at least 12 characters and is hashed like a reset one (argon2); changing it signs out every other browser (this one stays signed in) and deletes `<data_dir>/initial-owner-password`. `owner-password` prints the account's current name.

### Changed

- Integrations is the first tab (Integrations, Devices, Requests, Status, Account) and where sign-in lands.
- Devices: **Set up tablet** is the primary action; **New enrollment code** is a plain button next to it.
- Set up tablet: the modes (Set up, Update the companion, Undo) are tabs, not buttons. The page leads with one line and the browser's **Set up** button; the steps before plugging in, what setup changes, connection help and the command line (**Command line (Firefox)**, whose button is now **Create setup code**) are collapsed. The block list links moved to Integrations (Tablet).
- The installer's summary says to change the first password under Account, and names the user `owner` as fact only when that run created the account.

### Removed

- OIDC sign-in (owner decision, 2026-12-13: libreboox has a single owner): a config with `[auth.oidc]` is refused, `/auth/oidc/*` and `/.well-known/oauth-protected-resource` are gone, and the example config no longer shows the section. Passwords and passkeys stay.

## [2026.12.3] - 2026-12-13

### Added

- `install.sh --system` sets up Sync Gateway 3.2.2 Community: the package (downloaded from `packages.couchbase.com` over https and checked against SHA-256 values pinned in `install.sh`), installed with `apt-get --no-remove` (Debian, Ubuntu) or `rpm` (Fedora, RHEL; Couchbase's rpm has no digests, so the pinned SHA-256 stands in), the drop-in that silences the package's own service, `/etc/sync-gateway/libreboox.json` (only when missing; `LIBREBOOX_GATEWAY_RECONFIGURE=1` rewrites it, keeping the old file as `.bak` and its rosmar directory), `sync-gateway.service`, enabled and started, then waits for the admin API on loopback and reports it in the summary. It runs on a first install, on an update of an install that has none yet, and on a re-run of the same version. A 3.2.2 already installed is kept, another version is left alone with a warning; a failure only warns: fix the cause and run the installer again. `LIBREBOOX_GATEWAY=0` skips it; a user install points at the guide. Couchbase's Community Edition licence forbids redistribution, so no release bundle carries the package.

### Changed

- The installer's summary lists Sync Gateway's state and still ends with the owner's sign-in; guide section 2 describes the automatic setup and keeps the manual steps as "By hand", now checked against the pinned SHA-256 instead of the `.sha256` file next to the download.
- Release bundles are named `libreboox-<version>-<target>.tar.gz` (no `-offline`); `install.sh` downloads that name. Update, rollback and the installer's variables moved from `AIRGAP.md` to the guide's section 1.

### Removed

- Airgapped installs (owner decision, 2026-12-13: a tablet-cloud server is online by nature): `install.sh --archive`, `AIRGAP.md`, and the vendored source archive (`libreboox-<version>-src-vendored.tar.gz`) in releases. `install.sh` always downloads its release bundle and checks it against `SHA256SUMS`. AGENTS.md lists the manifest rules this departs from.

## [2026.12.2] - 2026-12-13

### Fixed

- `install.sh` takes whatever public URL you give it; it only asks again while the answer is empty. The 2026.12.1 checks on the URL's form are gone, so is the refusal of example hosts.

## [2026.12.1] - 2026-12-13

### Fixed

- `install.sh` asks again until the public URL is a real https host name (placeholders and example hosts are refused, also when preset) and prints the owner's sign-in (user and first password) on the terminal at the end of a first install, with the command that replaces it.

## [2026.12.0] - 2026-12-12

### Changed

- USB setup installs no VPN or DNS app and changes no network setting (owner decision, 2026-12-12): the RethinkDNS steps (install, `ACTIVATE_VPN`, always-on VPN, Private DNS) are gone from Setup, the step lists and both runners, and libreboox recommends no product. Undo still restores every `pkg:`, `setting:` and `appop:` key a record from an earlier version holds, online and offline.
- Docs: the guide's "Blocking BOOX hosts" section and endpoints.md say what to block with the firewall or DNS blocker of your choice; endpoints.md's Hosts table has a Block list column.

- The companion APK ships only inside the libreboox release: every offline bundle carries the release-signed `companion.apk` (pinned by `companion.lock`: version, GitHub release URL, SHA-256, certificate SHA-256), `install.sh` installs it to `<prefix>/share/libreboox/companion.apk` on install and update and writes `[app] companion_apk` into the config it generates (default `/usr/local/share/libreboox/companion.apk`). libreboox inspects it at start and whenever the file changes; without it, Set up tablet says "This libreboox has no companion bundled; install a release bundle or set companion_apk" and setup refuses. APK uploads are gone (routes, the 256 MiB body limit and the `tablet_app` table; migration `bundled_companion` drops uploaded rows, their files under `<data_dir>/apks/` are deleted at start).
- Release workflow: refuses to run while `companion.lock` is empty; downloads the pinned companion over https and checks its SHA-256, package, version and certificate before bundling it. `check-config` also prints `companion_apk=`; `libreboox inspect-apk FILE` prints an APK's package, version, SHA-256 and certificate.

- Scope: notebook PDF export dropped; cloud library from WebDAV directories planned
- Renamed from quire to libreboox: crate, binary, `/etc/libreboox/`, `/var/lib/libreboox`, unit and user, `LIBREBOOX__` environment prefix, `__Host-libreboox-session` cookie, `libreboox_` cluster ids. Nothing deployed, so the old names are accepted nowhere.
- Apache-2.0 licence (`LICENSE`); the trademark disclaimer is in the README and in the web app's footer.

### Added

- Block list: `docs/blocklist/libreboox-blocklist.txt` (one host per line) and `docs/blocklist/libreboox-hosts.txt` (`0.0.0.0` format), 36 BOOX and third-party hosts, generated from endpoints.md's Hosts table by `tests/blocklist.rs` (which fails when they drift). libreboox serves both to anyone at `/blocklist.txt` and `/blocklist-hosts.txt` (plain text, built in); Set up tablet links them. NTP and connectivity-check hosts stay off the list until the companion sets those Android settings (phase 2).
- Guide: setting up the tablet over USB (browser and command line), Tablet apps, release signing and the companion release for the owner (`keytool`, the companion's `scripts/release.sh`, `companion.lock`), Update and Undo, a Linux udev rule for the tablet, and what to do when the tablet does not connect. It replaces the guide's old enrollment-code-and-setup-script section.
- Set up tablet in the browser: on `/setup`, Chromium browsers run setup, update and undo over WebUSB with the same step list and rules as the script (the browser keeps its own adb key, so the tablet asks "Allow USB debugging?" once per browser); progress per step, plain-words help for a busy adb server, Linux USB permissions and a missing Allow, and a wait for the tablet's sign-in after the restart. Other browsers see the command-line route. The adb library (Tango, MIT) is vendored as one module built from pinned npm tarballs; it needs no WebAssembly, so the CSP is unchanged.
- `libreboox-setup.sh` (`/setup/libreboox-setup.sh`, download): the command-line route for USB setup, update and undo with Google's adb, for browsers without WebUSB. It runs the step list libreboox serves, records before values on libreboox and the tablet before each change, checks each APK's SHA-256, sends the setup code only as a header from a 0600 file (never to adb), and undoes from the tablet's copy of the setup record when libreboox cannot be reached. Provision's wait now also fails at once on `state=idle` (the companion's process died after `ok=started`): `wait.fail` is a list in the JSON step list and LF-separated in `lines`.
- Set up tablet (`/setup`): a setup session per press (setup code 256 bits, shown once, stored hashed, 30 minutes, bound to the owner) and the API both USB runners use under `/api/v1/setup/` (owner session or `Authorization: Setup <code>`): the step list for setup, update and undo as JSON or tab-separated `lines`, the stored APKs, fresh enrollment codes, step reports, the per-tablet setup record (keyed by the companion's installation id; before values and their undo commands; tables `setup_session`, `setup_record`) and whether the tablet signed in since setup started. The Devices page shows each tablet's setup record with an Undo link.
- Integrations → Tablet apps: the bundled companion read-only, with the version, SHA-256 and signing certificate (APK Signature Scheme v3, else v2) libreboox reads from it.
- Settings store (`setting` table, cached, live without restart). `templates_dir`, `ntp_hosts` and `captive_portal_url` move from `[app]` to Integrations (web app); a config that still has them is refused with a pointer.
- Template Hub with one-tap import: each template is a button that hands a `LibraryBean` to the notes app (`native.downloadLibrary`) through one same-origin script (`hub.js`; CSP `script-src 'self'`), with progress shown as text and already-added templates marked. Templates come from a folder on this server or a Nextcloud folder, cached under `<data_dir>/templates-cache/` (refreshed at most once a minute when the hub opens; the last list is kept and the page says so when Nextcloud fails). A file's `version` goes up whenever its MD5 changes (`template_version` table). Template files answer HEAD and carry Content-Length.
- Integrations page: add, test, remove (with Undo) Nextcloud accounts and replace their app passwords (stored, never shown); choose the template source (none, a folder on this server, a Nextcloud folder) with a Test that counts PDF and PNG files; set the captive-portal address and the NTP host.
- Deployment: `install.sh`, `scripts/bundle.sh`, systemd units for libreboox and Sync Gateway (`deploy/`), the nginx template (WebSocket `/replicate`, no body cap for note blobs), `deploy/sync-gateway.json.example`, `docs/guide.md`, `AIRGAP.md`, `README.md` and `scripts/check-deploy.sh`, which checks the deploy files or a running server.

- `libreboox serve --config <path>` and `libreboox check-config --config <path>`: config with an https `public_url`, a loopback Sync Gateway under `[app.gateway]`, and `LIBREBOOX__…` environment overrides.
- Owner sign-in (oc-kit local passwords and passkeys), `/healthz`, oc-kit security headers and host checks.
- Owner web UI: devices (one-time enrollment codes, revoke with Undo, last sign-in), the request record filtered by category, and a status page (Gateway admin, database, stored objects). The `owner` account is created on first start; `libreboox owner-password` sets a new one.

### Security

- The first owner password is no longer logged: the first start writes it to `<data_dir>/initial-owner-password` (mode 0600, never overwritten) and logs only the path; `libreboox owner-password` deletes that file.
- The request record keeps no device identifier: MACs in any spelling, serial-like words, addresses and any segment with unusual characters become `{id}`, and a listed telemetry path such as `statistics/person/{mac}` is recorded as its rule. Rows stored before are rewritten at every start.
- Device fingerprints and identity hints are HMAC-SHA256 under an installation key (migration `device_key`; old plain hashes are dropped and bind again).
- Nextcloud over plain http only for hosts on the local network; a refused Add no longer shows URL user info; the NTP override must be a host or IP literal with an optional port.

### Fixed

- A Sync Gateway 401 on the replication upgrade replaces the grant's backend session and connects once more.
- An owner's revoke keeps the device's grants through the Undo window, so Undo restores sync; they are purged once the revoke is final.
- An unreadable Nextcloud account list no longer deletes every app password at startup.
