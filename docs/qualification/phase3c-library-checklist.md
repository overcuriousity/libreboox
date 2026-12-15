# Phase 3c library: tablet checklist

Books ([guide](../guide.md) section 14) are checked on the Go 10.3; then [endpoints.md](../endpoints.md) changes `done, tablet: pending` to `done`.

**How:** do the action, then note the result: `confirmed`, or `differs:` and a note.

**Status (2026-12-15, one tablet: Go 10.3 a2655c9a, firmware 4.3.1):**
- Passed with 2026.12.16 and companion 0.4.1: web upload, bytes, the marker surviving reading and a bookmark, and the old delete row (its result led to the trash change).
- Partly passed: progress and bookmark (one tablet only); the marker with writing on a page.
- Passed with 2026.12.17: the two tablet's-trash rows (kept and restored, then deleted for good).
- Not testable, only one tablet (owner, 2026-12-15): the second tablet's half of progress and bookmark, "It reaches the second tablet" and the two-tablet upload. Rows that say "every tablet" or "both tablets" are checked on the one tablet.
- Open, not yet tried: the tablet's own "upload to cloud" and its record shape, the folder made on the tablet, Delete from Browse books, and every WebDAV row.
- [endpoints.md](../endpoints.md) keeps `done, tablet: pending` for books until the open rows pass.

## Books without WebDAV

**Before:** the tablet is set up and syncing (guide section 9). The owner has one tablet: rows that need a second one are not testable and stay so.

| To confirm | On the tablet | Result |
|---|---|---|
| A web upload appears on the tablet. | **Integrations, Library, Upload books**: one EPUB and one PDF. After a sync both are cloud books; a tap downloads and opens them. | confirmed 2026-12-15 (2026.12.16, companion 0.4.1): both in the Library as cloud books ("NEW", then the format after the download); the EPUB opens. |
| The bytes match. | `adb shell sha256sum` of the downloaded file equals `sha256sum` of the uploaded one. | confirmed 2026-12-15: both files under `.ksync/<uid>/reader/<book>/book/` have the uploaded SHA-256. |
| Progress and a bookmark sync. | Read a few pages, add a bookmark, close; open the book again (or on the second tablet): same page and bookmark. | partly confirmed 2026-12-15 (one tablet): after reading to page 4 and a bookmark, the book record holds `progress` "4/45" and a bookmark record (`modeType` 2, `pageNumber` 3, `documentId` the book) exists; both carry Couchbase Lite's synced flag (0x08), so they were pushed. The second tablet's half is not testable (one tablet, owner 2026-12-15). |
| The tablet's "upload to cloud" lands in libreboox. | Upload a book stored only on the tablet to its cloud library. Within a minute the Library page lists it as "From the tablet"; **Download** gives the same bytes. | |
| It reaches the second tablet. | After a sync on the second tablet the book is in its cloud library and opens. | not testable: the owner has one tablet (owner, 2026-12-15). |
| Record shape of a tablet-made book. | Note the record (`<uid>#<id>` in `<uid>-READER_LIBRARY`: fields, `status`, `nativeAbsolutePath`, OSS key). With this, decide whether **Delete** can be offered for "From the tablet" books (today: Download only). | |
| The `librebooxBook` marker survives reading and annotating. | Open an uploaded book, read a few pages, write on a page, add a bookmark, sync. Read the record `<uid>#<id>`: `librebooxBook` is still there. If not, note it: libreboox then decides by the ids it published (Delete must still work, the book must not be listed twice). || reading and a bookmark confirmed 2026-12-15 (2026.12.16): the record read from the tablet's Couchbase Lite database still has `librebooxBook` after both. Writing on a page not tested yet. Partly confirmed 2026-12-14 (2026.12.13): a book highlighted on the tablet is listed once in **Browse books** after its sync; the record itself was not read. Its first sync failed until nginx allowed uploads over 1 MB (`client_max_body_size 0`). |
| (2026.12.16 behaviour, replaced) Deleting an uploaded book on the tablet deletes it on libreboox. | Delete an uploaded book from the tablet's cloud library, sync. Within two minutes it is gone from **Browse books**, its **Download** with it; note the record's `status` (or that it was deleted). | confirmed 2026-12-15 (2026.12.16): gone from **Browse books** ("1 book") within two minutes. On the tablet **Löschen** moves the book to the Library's trash (**Papierkorb**): the record keeps `librebooxBook` and gets `status` 1; the local file goes. **Restore** from that trash sets `status` 0 again, but libreboox has deleted its copy by then: the entry stays in the Library with a dashed border and "This book cannot be opened" (upload it from the original device). **Delete permanently** in the trash deletes the record (a tombstone). Owner decision 2026-12-15: keep the book while it is in the tablet's trash (next two rows). |
| A book in the tablet's trash stays, and a restore works. | **Delete** an uploaded book in the tablet's Library (it goes to the Library's trash, **Papierkorb**), sync. **Browse books** still lists it, "In the tablet's trash", and the Books line counts it. Restore it in the tablet's trash: it is back in the Library and opens after its download; **Browse books** lists it "In library" again. | confirmed 2026-12-15 (2026.12.17, test PDF from the web upload): after **Löschen** the record has `status` 1 with the marker, synced; the tablet deleted its local copy at once (the cloud has it). **Browse books** listed it "In the tablet's trash" and the Books line counted it. Restored from the Papierkorb: `status` 0, synced; the download gave the uploaded SHA-256 and the PDF opens; **Browse books** listed it "In library" and the count went. On the tablet the restored book does not show on the Library's shelf view ("Bücher (0)") until it is opened from the Library's search; that is the vendor app, not libreboox. |
| Deleting it for good on the tablet deletes it on libreboox. | Move the book to the tablet's trash again, then **Delete permanently** there, sync. Within two minutes it is gone from **Browse books** (a WebDAV book: under **Deleted**). | confirmed 2026-12-15 (2026.12.17): **Vollständig löschen** turned the record into a tombstone (`kv_del_default`, synced after the next sync); the book left **Browse books** within two minutes. |
| A book moved into a folder made on the tablet is still libreboox's. | Create a folder in the tablet's Library, move a cloud book of libreboox's into it, sync; then delete the book on the tablet for good (**Delete**, then **Delete permanently** in the trash). Within two minutes it is gone from **Browse books** (WebDAV books: under **Deleted**). | |
| Two tablets uploading the same book list it once. | Upload the same file from both tablets ("upload to cloud"). The list shows it once; uploading it in the web app says "Already in the library … from the tablet." | not testable: the owner has one tablet (owner, 2026-12-15). |
| Delete of an uploaded book leaves every tablet. | **Delete** an uploaded book in Browse books (not **Undo**). After a minute and a sync it is gone from the tablet's cloud library; libreboox's copy is gone. | |

## Import from WebDAV

**Before:** a WebDAV account exists; a test folder holds one EPUB and one PDF, and a subfolder holds another EPUB. Add the folder with **Add folders**, **Include subfolders** off. Press **Check now**.

| To confirm | On the tablet | Result |
|---|---|---|
| An EPUB and a PDF appear as cloud books. | After a sync, both are in the cloud library; the Library page lists them as "WebDAV · <folder>". | |
| The bytes match. | `adb shell sha256sum` of the downloaded file equals `sha256sum` of the WebDAV original. | |
| The subfolder file appears only with **Include subfolders**. | Not listed at first. **Edit**, tick Include subfolders, **Check now**, sync: it appears. | |
| A replaced file replaces its book. | Read and annotate the PDF on the tablet, then change it on WebDAV (new content, same name), **Check now**: the new one is published; within a minute and a sync the old one leaves the tablet (its progress and annotations with it, accepted). | |
| A file deleted upstream takes its book. | Delete the EPUB on WebDAV, **Check now**: within a minute and a sync the book leaves the tablet. With a subfolder made unreadable, nothing is taken. | |
| A moved file keeps its book. | Move the EPUB into another listed folder, **Check now**: it stays on the tablet with its annotations. | |
| Deleting on the tablet leaves the WebDAV file. | Delete a book on the tablet for good (**Delete**, then **Delete permanently** in the trash); the file is still on WebDAV and does not come back after the next check. | |
| Nothing is written to WebDAV. | Write on a PDF from the folder, sync, wait 10 minutes: Nextcloud shows no new version of the file. | |
| The picker moves one level at a time and keeps ticks. | **Add folders**: open a folder, tick a subfolder, go back up with the path, tick another: **Selected (2)**; **Add 2 folders** lists both. | |
| A deleted WebDAV book stays away. | Delete a WebDAV book on the tablet for good (**Delete**, then **Delete permanently** in the trash), or with **Delete** in Browse books. After a minute and a sync it is gone from the tablet; **Deleted (1)** lists it; **Check now** does not bring it back. **Publish again**: after the check it starts and a sync, it is back on the tablet as a new book. | |
| Removing a folder and its books. | **Edit**, **Remove…**, **Remove folder and its books…**: the button stays off until the folder's name is typed exactly; then, after a minute or two and a sync, its books are gone from the tablet's Library; the WebDAV files are still there. | |
| Removing with the books kept. | **Remove folder, keep books**: the books stay in the Library, listed as "Kept from WebDAV"; **Delete** on one takes it off the tablet. | |
