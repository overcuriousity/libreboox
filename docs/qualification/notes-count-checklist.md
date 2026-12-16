# Notes count: tablet checklist

The **Notes** row of the Integrations overview ([guide](../guide.md) section 15) compares the notebooks libreboox holds in Sync Gateway with the companion's count on each tablet. Check it on the Go 10.3 (Android 15) before the release that has it.

**How:** do the action, then note the result: `confirmed`, or `differs:` and a note.

**Status (2026-12-16):** passed: the count matches (2026-12-14). Tablet side passed 2026-12-16 (libreboox 2026.12.19, companion 0.4.1): a new notebook, the trash, notebooks in folders and a folder in the trash; libreboox's number on Integrations for each is the owner's check. The not-synced warning passed as well (the hour skipped on the server). Nothing open.

## What the design rests on

Read on 2026-12-14 (tablet a2655c9a), column names and numbers only.

| Found | How | Result |
|---|---|---|
| The notes app's provider is readable without a permission. | `adb shell content query --uri content://com.onyx.android.sdk.note.ContentProvider/NoteModel --projection type:status` | One row per notebook (`type` 1) and folder (`type` 0); 6 notebooks and 1 folder, all `status` 1. Columns include `type`, `status`, `pageCount`, `cloudNoteSize`, `noteSyncStatus`. |
| What `status` means. | The notes app's code: deleting a notebook sets `status` 0, restoring it sets 1; ksync copies `type` and `status` unchanged into the synced document. | 1 live, 0 in the notes app's trash. libreboox and the companion count `type` 1 with `status` 1 (or no `status`). |

## Not yet confirmed

| To confirm | On the tablet | Result |
|---|---|---|
| The synced notebooks are in channel `<uid>-NOTE_TREE` and look like the notes app's rows (`type`, `status`, `title`). | Sync notes, then read one document of the channel on the server (`_changes?filter=sync_gateway/bychannel&channels=<uid>-NOTE_TREE&include_docs=true&limit=1` on the admin port); look at field names only. || confirmed 2026-12-14 (2026.12.13), indirectly: the count read from that channel matches the tablet (next row). 2026.12.12 read `<uid>-NOTE` and counted 0. |
| The Notes count on Integrations matches the tablet. | Open the companion (its home screen shows "Notebooks on this tablet: n"), wait a minute, open Integrations: the Notes row shows the same number for libreboox and for the tablet. || confirmed 2026-12-14 (2026.12.13, companion 0.4.0): 6 and 6. |
| A new notebook is counted. | Create a notebook, let it sync, open the companion: both numbers go up by one within a minute or two. | tablet side confirmed 2026-12-16: the notes app's rows and the synced `NOTE_TREE` copy went from 8 to 9 live notebooks, the new record synced within seconds; the companion showed 9. libreboox's number: owner. |
| A notebook in the trash is not counted. | Delete a notebook in the notes app, let it sync, open the companion: both numbers go down by one. Restore it: both go back up. | tablet side confirmed 2026-12-16: delete set `status` 0, synced; 9 to 8, the companion showed 8. Restore from the Papierkorb set `status` 1, synced; back to 9. libreboox's number: owner. |
| A notebook moved into a folder is still counted. | Make a folder in the notes app, move a notebook into it, let it sync. | confirmed 2026-12-16 (tablet side): the record's `parentUniqueId` became the folder's, the folder record synced too; the count stayed 9. Notebooks in nested and locked folders ("Arbeit") are counted as well. |
| A folder in the trash takes its notebooks out of the count. | Delete a folder that holds a notebook; restore it. | confirmed 2026-12-16 (tablet side): deleting the folder set `status` 0 on the folder and on the notebook in it, both synced; 9 to 8. Restoring the folder set both back to 1 in the notes app, but only the folder's change synced at once: the notebook stayed `status` 0 in the synced copy (8 synced, 9 on the tablet) until the notes app's own sync button (**Synchronisieren**) was pressed. Vendor behaviour; until the next sync libreboox counts one fewer, and after an hour the row would say "not all notes have synced yet", which is then true. |
| A notebook that has not synced shows the warning. | Turn notes sync off, create a notebook, open the companion. After an hour the row says "not all notes have synced yet"; turn sync on again and the warning goes. | confirmed 2026-12-16 (libreboox 2026.12.19, companion 0.4.1): notes sync off (notes app, **Notizeneinstellungen**, **Sync-Schaltfläche**; the companion then says "Notebook sync: paused"), a new notebook stayed unsynced; the companion reported 10, the Notes row showed "9 notebooks on libreboox · tablet … 10 notebooks". To skip the hour the owner moved `tablet_notes.ahead_since` back 3600 s on the server; the row then added "not all notes have synced yet". Sync on again: the notebook synced, the companion reported 10, and the owner saw the warning go. The hour itself is covered by libreboox's tests, not by this row. |
