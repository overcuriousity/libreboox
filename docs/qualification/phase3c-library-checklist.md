# Phase 3c library: tablet checklist

Books ([guide](../guide.md) section 14) are checked on the Go 10.3; then [endpoints.md](../endpoints.md) changes `done, tablet: pending` to `done`.

**How:** do the action, then note the result: `confirmed`, or `differs:` and a note.

## Books without WebDAV

**Before:** the tablet is set up and syncing (guide section 9). A second BOOX tablet signed in to the same libreboox helps for the rows that name it.

| To confirm | On the tablet | Result |
|---|---|---|
| A web upload appears on the tablet. | **Integrations, Library, Upload books**: one EPUB and one PDF. After a sync both are cloud books; a tap downloads and opens them. | |
| The bytes match. | `adb shell sha256sum` of the downloaded file equals `sha256sum` of the uploaded one. | |
| Progress and a bookmark sync. | Read a few pages, add a bookmark, close; open the book again (or on the second tablet): same page and bookmark. | |
| The tablet's "upload to cloud" lands in libreboox. | Upload a book stored only on the tablet to its cloud library. Within a minute the Library page lists it as "From the tablet"; **Download** gives the same bytes. | |
| It reaches the second tablet. | After a sync on the second tablet the book is in its cloud library and opens. | |
| Record shape of a tablet-made book. | Note the record (`<uid>#<id>` in `<uid>-READER_LIBRARY`: fields, `status`, `nativeAbsolutePath`, OSS key). With this, decide whether **Remove** can be offered for "From the tablet" books (today: Download only). | |
| The `librebooxBook` marker survives reading and annotating. | Open an uploaded book, read a few pages, write on a page, add a bookmark, sync. Read the record `<uid>#<id>`: `librebooxBook` is still there. If not, note it: libreboox then decides by the ids it published (Remove and Hide must still work, the book must not be listed twice). || partly confirmed 2026-12-14 (2026.12.13): a book highlighted on the tablet is listed once in **Browse books** after its sync; the record itself was not read. Its first sync failed until nginx allowed uploads over 1 MB (`client_max_body_size 0`). |
| A book deleted on the tablet shows as such. | Delete an uploaded book from the tablet's cloud library, sync. Within a minute the list (**Browse books**) shows "Deleted on the tablet"; note the record's `status` (or that it was deleted). **Check now** does not bring it back. **Publish again**: after a sync it is back on the tablet as a new book. | |
| Two tablets uploading the same book list it once. | Upload the same file from both tablets ("upload to cloud"). The list shows it once; uploading it in the web app says "Already in the library … from the tablet." | |
| Remove of an uploaded book leaves every tablet. | **Remove** an uploaded book (not **Undo**). After a minute and a sync it is gone from both tablets' cloud library; libreboox's copy is gone. | |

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
| Deleting on the tablet leaves the WebDAV file. | Delete a book on the tablet; the file is still on WebDAV and does not come back after the next check. | |
| Nothing is written to WebDAV. | Write on a PDF from the folder, sync, wait 10 minutes: Nextcloud shows no new version of the file. | |
| The picker moves one level at a time and keeps ticks. | **Add folders**: open a folder, tick a subfolder, go back up with the path, tick another: **Selected (2)**; **Add 2 folders** lists both. | |
| Hide keeps a book away. | **Hide…** a WebDAV book: the dialog says what is deleted; **Hide**. After a minute and a sync it leaves the tablet; **Check now** does not bring it back. **Hidden (1)**, **Show**: after the check it starts, it is back as a new book. | |
| Removing a folder and its books. | **Edit**, **Remove…**, **Remove folder and its books…**: the button stays off until the folder's name is typed exactly; then, after a minute or two and a sync, its books are gone from the tablet's Library; the WebDAV files are still there. | |
| Removing with the books kept. | **Remove folder, keep books**: the books stay in the Library, listed as "Kept from WebDAV"; **Remove** on one takes it off the tablet. | |
