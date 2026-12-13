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
| Remove of an uploaded book leaves every tablet. | **Remove** an uploaded book (not **Undo**). After a minute and a sync it is gone from both tablets' cloud library; libreboox's copy is gone. | |

## Import from WebDAV

**Before:** a WebDAV account exists; a test folder holds one EPUB and one PDF, and a subfolder holds another EPUB. Add the folder with **Add folders**, **Include subfolders** off. Press **Check now**.

| To confirm | On the tablet | Result |
|---|---|---|
| An EPUB and a PDF appear as cloud books. | After a sync, both are in the cloud library; the Library page lists them as "WebDAV · <folder>". | |
| The bytes match. | `adb shell sha256sum` of the downloaded file equals `sha256sum` of the WebDAV original. | |
| The subfolder file appears only with **Include subfolders**. | Not listed at first. **Edit**, tick Include subfolders, **Check now**, sync: it appears. | |
| A replaced file appears as a second book. | Change the PDF on WebDAV (new content, same name), **Check now**: the new one shows beside the old. | |
| Deleting on the tablet leaves the WebDAV file. | Delete a book on the tablet; the file is still on WebDAV and does not come back after the next check. | |
| Nothing is written to WebDAV. | Write on a PDF from the folder, sync, wait 10 minutes: Nextcloud shows no new version of the file. | |
| The picker moves one level at a time and keeps ticks. | **Add folders**: open a folder, tick a subfolder, go back up with the path, tick another: **Selected (2)**; **Add 2 folders** lists both. | |
| Hide keeps a book away. | **Hide** a WebDAV book: after a minute and a sync it leaves the tablet; **Check now** does not bring it back. **Hidden (1)**, **Show**: after the next check it is back as a new book. | |
| Removing a folder and its books. | **Edit**, **Remove…**, **Remove folder and its books…**: the button stays off until the folder's name is typed exactly; then, after a minute or two and a sync, its books are gone from the tablet's Library; the WebDAV files are still there. | |
| Removing with the books kept. | **Remove folder, keep books**: the books stay in the Library. | |
