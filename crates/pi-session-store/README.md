# pi-session-store

Pure, zero-disk Pi v4 session history, context projection, recovery reduction, and pluggable storage ports.

`pi-session-store` has no `std::fs`, `same-file`, `tempfile`, or `tokio` dependencies in `[dependencies]`. It owns:

- **v4 History Model & Pure Codec:** `SessionHeader`, `SessionRecord`, `SessionEntry`, `SessionMutation`, `SessionDocument`, `SessionStore`, `decode_jsonl_bytes`, `encode_mutations_jsonl`, and `encode_session_jsonl`.
- **Projection & Pure Reduction:** branch/context projection, isolated fork provenance, usage ledgers, and pure interrupted-operation recovery reduction.
- **Pluggable Storage Ports:**
  - `SessionJournalBackend`: structured mutation persistence (`append_mutations(&mut self, &[SessionMutation])`), deferred `materialize`, `load`, transactional `fork_staged` + `ForkRollbackGuard`, sibling allocation, isolated child launch/restore, and rollback retirement.
  - `SessionBackendSpec`: cloneable backend factory plus optional `storage_key` and `session_file`.
  - `SessionRepository`: listing, backend allocation, reopening, document reads, locator normalization, and deletion.
  - `InMemorySessionRepository`: full zero-disk reference implementation supporting deferred materialization, reopen, fork, and isolated child sessions.

Hosts can implement `SessionJournalBackend` and `SessionRepository` against SQLite, Postgres, S3, CBOR, or any custom storage without modifying `pi-session`. Local `.jsonl` file storage lives in [`crates/pi-session-jsonl`](../pi-session-jsonl/README.md).
