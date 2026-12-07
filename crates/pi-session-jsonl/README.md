# pi-session-jsonl

Optional local `.jsonl` session storage adapter built on [`pi-session-store`](../pi-session-store/README.md).

This crate owns all filesystem-specific Pi v4 JSONL persistence:

- **`JsonlJournalBackend`**: deferred-materialization local `.jsonl` implementation of `SessionJournalBackend` with atomic fork staging, sibling path allocation, isolated child session directories, and `sync_data` durability.
- **`JsonlSessionRepo`**: bucketed local directory catalog implementing `SessionRepository`, plus exact-ID resolution and new-session path allocation.
- **File Helpers**: `create_jsonl`, `create_deferred_jsonl`, `open_jsonl`, `open_jsonl_handle`, `read_jsonl`, `read_jsonl_transcript`, `fork_jsonl_to_path`, `jsonl_metadata`, `comparable_path`, and `isolated_session_path`.
- **Atomic Import Staging**: `stage_session_import` and `StagedSessionImport` using `same-file` handle identity verification to guarantee rollback removes only the file created by that stage.

Generic SDK embedders that do not want local `.jsonl` files should depend on `pi` / `pi-session` / `pi-session-store` directly rather than this crate.
