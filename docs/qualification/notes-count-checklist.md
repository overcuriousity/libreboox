# Notes count: tablet checklist

The **Notes** row of the Integrations overview ([guide](../guide.md) section 15) compares the notebooks libreboox holds in Sync Gateway with the companion's count on each tablet. Check it on the Go 10.3 (Android 15) before the release that has it.

**How:** do the action, then note the result: `confirmed`, or `differs:` and a note.

**Status (2026-12-15):** passed: the count matches (2026-12-14). Open: a new notebook, the trash, and the not-synced warning.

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
| A new notebook is counted. | Create a notebook, let it sync, open the companion: both numbers go up by one within a minute or two. | |
| A notebook in the trash is not counted. | Delete a notebook in the notes app, let it sync, open the companion: both numbers go down by one. Restore it: both go back up. | |
| A notebook that has not synced shows the warning. | Turn notes sync off, create a notebook, open the companion. After an hour the row says "not all notes have synced yet"; turn sync on again and the warning goes. | |
