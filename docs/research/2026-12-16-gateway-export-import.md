# Sync Gateway 3.2.2 on rosmar: export, import, purge (backup)

Date: 2026-12-16. Fixture: `scripts/gateway-fixture.sh up`; tests: `tests/gateway_real.rs`
(`LIBREBOOX_TEST_GATEWAY=1 cargo test -p libreboox --test gateway_real`, 8 passed).

What `gateway::Client` does, and what the real Gateway showed:

- **List**: admin `GET /{db}/_changes?style=all_docs&active_only=false&include_docs=false&limit=n[&since=s]`
  with no channel filter lists every document, tombstones with `"deleted": true`; `changes[0].rev` is the
  winning revision. The feed also carries `_user/` entries; they are skipped. At the end `last_seq` equals `since`.
- **Export**: `GET /{db}/{id}?rev=<rev>&revs=true&attachments=true` needs `Accept: application/json`:
  without it a document with attachments comes back as `multipart/related`. The reply holds `_rev`,
  `_revisions` (`start`, `ids`) and `_attachments` with base64 `data` inline. A tombstone's export is only
  `_deleted`, `_id`, `_rev`, `_revisions`.
- **Import**: `POST /{db}/_bulk_docs {"new_edits": false, "docs": [...]}` keeps `_rev` and `_revisions`;
  inline attachment data (a 5 MB one, SHA-256 equal after the round trip) is accepted, so no per-document
  `PUT ?new_edits=false` fallback is needed. The reply is one entry per document; a failed one has `error`.
- **Tombstones need an owner**: the sync function runs on an imported tombstone, which has no body and (after a
  purge) no old document, so it answers `403 outside native library`. `export_doc` adds `user` = the exporting
  server's uid and `dbId` = `<uid>-` to a tombstone that lacks them (the exporting server owns the document);
  `import_docs` sends documents as given. The Gateway drops the body again but keeps the channel: a tombstone
  exported with uid A and imported through a Client for uid B is in channel A in the admin
  `_changes?filter=sync_gateway/bychannel&channels=A` and in the public feed of a user granted A
  (`a_tombstone_imported_on_another_server_stays_in_its_owners_channel`). The grant must exist before the
  import: Sync Gateway does not backfill a tombstone to a user granted its channel later (also true for a tombstone
  written normally).
- **Time**: `export_doc` and the `_bulk_docs` call have a 5 minute request timeout (the client's is 20 s).
- **Purge**: `POST /{db}/_purge {"<id>": ["*"]}` removes documents, tombstones too; the reply is
  `{"purged": {"<id>": ["*"]}}`. `purge_all` pages `_changes` by `since` (not from the start: `_user/` entries
  are never purged) in batches of 200.
- **User**: `DELETE /{db}/_user/{name}`; a missing user is 404, which counts as done.

The fixture has one database, so the backup tests purge everything in it and every test in
`gateway_real.rs` holds one lock (`SERIAL`).
