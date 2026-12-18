# Stored server addresses in synced documents (backup onto a new address)

Date: 2026-12-16. Question: after a restore onto a server with a different address, do the restored
Sync Gateway documents still point at the old address, so that something breaks?

**Status: answered (tablet checked 2026-12-18). No synced document holds the server's address, so a
restore onto a new address needs no rewrite.** No rewrite code was written (spec §5.8: only if a
stored document holds the host).

## What is known

- libreboox's own Gateway documents hold tablet paths and OSS object keys, not hosts. The fixture's
  documents, and the code that writes them, carry no `https://` address of the server.
- The `aliyunAI` cloud-config document (`<uid>-cloudconfig-aliyunAI`) does name where the tablet
  uploads a book. libreboox republishes it at every start with the current address, so a restored
  copy is replaced by one with the new address.
- The URLs the tablet sends are built from its current cluster entry (the companion's setup), not
  read from a synced document. After **Unenroll** and **Set up tablet** that entry names the new
  address.

## What the tablet holds (checked 2026-12-18)

The BOOX apps keep their synced Couchbase Lite databases on shared storage, in
`/storage/emulated/0/.ksync/couch/<uid>-<scope>.cblite2/db.sqlite3` (readable over adb without root).
All of them were pulled (26 databases, about 14 000 documents: notes and their per-notebook
databases, NOTE_TREE, READER_LIBRARY, MESSAGE, CALENDAR_TREE, APP_DATA) and every document body
(`kv_default.body`, Fleece, strings stored as plain bytes) was searched with SQLite `instr`:

| Searched for | Documents that hold it |
|---|---|
| `http` (any URL) | 0 |
| the libreboox host name | 1, inside a local file path of a third-party sync app (`nativeAbsolutePath` of a book), not a URL |
| `libreboox` | MESSAGE and a few NOTE_TREE / READER_LIBRARY records: libreboox's own marker and ids, no address |

So documents the tablet writes (notes, annotations, reading data, library records) refer to objects
by key and to files by local path, never by a URL of the server. The pulled copy was deleted after the
search; no contents are recorded here.

## Result

An address change is supported: libreboox's own documents hold no address, the cloud-config document
is republished with the current address at start, and the tablet's documents hold none. After
**Unenroll** and **Set up tablet** the tablet uses the new address.
