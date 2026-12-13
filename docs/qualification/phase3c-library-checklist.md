# Phase 3c library: tablet checklist

Books from WebDAV folders ([guide](../guide.md) section 14) are checked on the Go 10.3; then [endpoints.md](../endpoints.md) changes `done, tablet: pending` to `done`.

**Before:** the tablet is set up and syncing (guide section 9); a WebDAV account exists; a test folder holds one EPUB and one PDF, and a subfolder holds another EPUB. **Library** has the folder with **Include subfolders** off. Press **Check now**.

**How:** do the action, then note the result: `confirmed`, or `differs:` and a note.

| To confirm | On the tablet | Result |
|---|---|---|
| An EPUB and a PDF appear as cloud books. | After a sync, both are in the cloud library; the page shows them "In library". | |
| A tap downloads and opens them. | Tap each; it downloads and opens. | |
| The bytes match. | `adb shell sha256sum` of the downloaded file equals `sha256sum` of the WebDAV original. | |
| Progress and a bookmark sync. | Read a few pages, add a bookmark, close; open the book again (or on a second device): same page and bookmark. | |
| The subfolder file appears only with **Include subfolders**. | Not listed at first. Tick the box, **Check now**, sync: it appears. | |
| A replaced file appears as a second book. | Change the PDF on WebDAV (new content, same name), **Check now**: the new one shows beside the old. | |
| Deleting on the tablet leaves the WebDAV file. | Delete a book on the tablet; the file is still on WebDAV and does not come back after the next check. | |

## Write-back, folder picker and removal

Guide section 14. **Before:** a second test folder is added with the picker (**Choose folders**) in mode **Annotations go into the file**, holding one PDF assignment; the first folder stays **Read only** and holds a copy of the same PDF. Capture is not needed. Nextcloud is the test server (its Versions and a PDF viewer such as the Files app's are used below).

| To confirm | On the tablet | Result |
|---|---|---|
| The picker lists the account's folders and adds the ticked ones. | **Choose folders**, open a subfolder, tick it, **Add folders**: it appears in the list with the chosen mode. | |
| Strokes appear as annotations in the PDF. | Write on the assignment PDF (pen and marker), sync. About 3 to 4 minutes later the status shows "Written back <time>"; the file opened in a Nextcloud PDF viewer shows the strokes as annotations, in the right place. | |
| The page itself is unchanged. | The viewer's text and layout are the same as before; only annotations were added. | |
| Erasing removes them. | Erase some strokes on the tablet, sync, wait: the next write shows them gone in the viewer; erase all: the original is back. | |
| Side notes, typed text and shapes are not drawn. | On a book that also has pen strokes, add one of each; none appears in the PDF; the status says "Not drawn: …" with the counts. | |
| The read-only copy stays untouched. | The copy in the Read only folder is byte-for-byte what it was (Nextcloud shows no new version). | |
| An earlier version is kept. | In Nextcloud, the file's Versions list the version before the write. | |
| A Nextcloud edit stops write-back for that copy. | Change the PDF in Nextcloud, **Check now**: the old copy shows "Changed on the WebDAV server, not written back."; the changed file appears as a new book on the tablet after a sync; write on the old book: nothing is written, the edited file is never overwritten with the old version; write on the new book: after the quiet time its handwriting is written into the edited file. | |
| Removing a folder and its books. | **Remove**, **Remove folder and its books…**: the button stays off until the folder's name is typed exactly; then, after a minute or two and a sync, its books are gone from the tablet's Library; the WebDAV files are still there. | |
| Removing with the books kept. | **Remove folder, keep books**: the books stay in the Library. | |
