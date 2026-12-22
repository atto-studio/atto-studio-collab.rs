# Additive notes — 2026-12-20

## What was added

- `tests/additive_contracts.rs` — 12 new integration tests exercising only
  the public API, covering cases not asserted by `tests/collab.rs`:
  - Identifier and `OpId` boundaries: `MAX_ID_LEN` accepted, one more
    rejected, digit-leading ids, `FromStr`/`TryFrom`/`Display`, and
    `OpId` total ordering.
  - The `Role` capability matrix (`can_edit` / `can_manage`).
  - The `MAX_PARTICIPANTS` cap.
  - Unicode and emoji inserts, and causal-order validation (`id` must
    follow its anchor/target) across different participants.
  - Same-participant concurrent inserts at one anchor recording no
    conflict, with deterministic rendering order.
  - `import_ops` sorting reversed input, duplicate re-import applying
    nothing, and the `MAX_BATCH_OPS` limit rejecting before any op applies.
  - Empty reconciliation, unknown-participant reconciliation, and
    `buffered_ops` for unknown participants.
  - Presence TTL edges (future-but-within-TTL, TTL 0), overwrite, and
    idempotent clearing.
  - Participant removal clearing presence and offline buffers, plus
    unknown actor/target errors.
  - Sync JSON excluding offline buffers, the `Session` serde round-trip,
    oversized payload rejection, and duplicate-participant rejection.
  - `Session` debug output not leaking document text.
  - Stable error codes for every `CollabError` variant.

No existing file was modified and no dependency was added.

## Atto fixture

Skipped. This crate has no `.atto` fixtures (it is a Rust CRDT state
machine with no Atto source parsing), so adding an `.atto` file here would
be inert and misleading. None was added.

## Remaining gaps

- Windows builds/tests are **NOT_EXECUTED** (no Windows runner configured);
  only Linux CI and local macOS execution have been observed.
- Licensing is **pending**: no `LICENSE` file exists and public visibility
  is not a license grant.
- The crate is `publish = false`; nothing is published.
- No network transport, WebSocket server, or UI conflict presentation is
  implemented; the CRDT is char-level only.

## Future work

1. Add a transport-level test that exchanges `to_sync_json` payloads
   between two replicas over a real channel and verifies convergence.
2. Add a conflict-cap test at `MAX_CONFLICTS` and a document-op cap test
   at `MAX_DOC_OPS` to pin the remaining resource limits.
3. Decide and record a license, then revisit `publish = false` only after
   the sync format is frozen.
