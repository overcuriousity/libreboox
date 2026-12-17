# Backup and restore: checklist

Backup and restore are in guide section 12. These rows need the owner's server and the tablet.

**How:** do the action, then note the result: `confirmed`, or `differs:` and a note.

| To confirm | Who | Result |
|---|---|---|
| **Download backup** on the owner's server gives a .tar file. | Server (owner) | |
| The backup restores on a fresh test install with a different host name: the page shows the summary, typing `restore` starts it, libreboox restarts. | Server (owner) | |
| On the tablet, **Unenroll** works, then Devices, **Set up tablet** pairs it with the test install. | Tablet (agent over adb) | |
| Books, notes, reading progress, templates and AI answers are all present on the test install and the tablet. | Tablet (agent over adb) | |
| A note made after the backup: its text and strokes arrive. Pages uploaded to the old server may be missing. | Tablet (agent over adb) | |
