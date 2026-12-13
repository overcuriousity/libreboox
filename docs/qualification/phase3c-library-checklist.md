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
