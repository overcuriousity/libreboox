# Stored server addresses in synced documents (backup onto a new address)

Date: 2026-12-16. Question: after a restore onto a server with a different address, do the restored
Sync Gateway documents still point at the old address, so that something breaks?

**Status: partly answered. The tablet was not connected, so the part that needs it is not checked.**
No rewrite code was written (spec §5.8: only if a stored document holds the host).

## What is known

- libreboox's own Gateway documents hold tablet paths and OSS object keys, not hosts. The fixture's
  documents, and the code that writes them, carry no `https://` address of the server.
- The `aliyunAI` cloud-config document (`<uid>-cloudconfig-aliyunAI`) does name where the tablet
  uploads a book. libreboox republishes it at every start with the current address, so a restored
  copy is replaced by one with the new address.
- The URLs the tablet sends are built from its current cluster entry (the companion's setup), not
  read from a synced document. After **Unenroll** and **Set up tablet** that entry names the new
  address.

## What is not yet confirmed

Whether documents the tablet itself wrote (notes, annotations, covers, reading data) store an
absolute URL of the own store, `https://<host>/...` or `https://<bucket>.<host>/...`. If they do,
those links point at the old address after a restore onto a new one. The guide therefore says an
address change is "not yet confirmed" for data the tablet wrote.

## How to check

The plan's Task 7, Step 1, with the tablet connected (adb at `~/Android/Sdk/platform-tools/adb`):

1. Pull the notes and reader Couchbase Lite databases the BOOX apps keep, or read the Gateway
   documents of the owner's notes (admin port, `_changes` with `include_docs`), and search them for
   the libreboox host name and for `https://`. Take the host name from the companion's cluster entry.
2. Search the server's Gateway documents the same way.
3. Record what holds a host and in which field, with document types only: no contents, no personal data.
4. If some do, add a rewrite after the restore (new revisions, other hosts left alone, same port rule
   as `oss::own_key`). If none do, write that here and say in the guide that an address change is supported.
