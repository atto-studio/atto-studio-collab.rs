# atto-studio-collab.rs

Collaborative document editing for [Atto Studio](https://github.com/atto-studio), a native Rust IDE and model-independent AI coding harness.

## Status

Design and bootstrap phase. The capabilities below are planned, not implemented or verified. No production release or passing CI is claimed.

## Scope and ownership

Coordinates shared revisions; desktop owns local rendering.

## Planned capabilities

- Concurrent human and agent operations
- Conflict resolution and presence
- Offline reconciliation and authorization

## Security and correctness requirements

Preserve unsaved edits and enforce revision preconditions; distinguish convergence from semantic conflict; authorize every participant.

## Qualification criteria

Replay concurrent human/agent edits, duplicates, partitions and reconnects; verify no silent data loss. Record exact revisions, commands, platform and actual outcomes. Unexecuted checks remain NOT_EXECUTED.

## First implementation milestone

Replay concurrent edits and demonstrate convergence or explicit conflict.

## Ecosystem

- [Desktop IDE](https://github.com/atto-studio/atto-studio.rs): first-class source, agent chat and terminal tabs.
- [Harness](https://github.com/atto-studio/atto-harness.rs) and [agent runtime](https://github.com/atto-studio/atto-agent.rs): reusable headless execution.
- [Protocol](https://github.com/atto-studio/atto-studio-protocol.rs): versioned internal contracts.
- [Atto language and tooling](https://github.com/atto-lang): canonical syntax, compiler, indexing and developer services.

## Engineering principles

Local-first, model-independent, explicit permissions, bounded resources, recoverable state and reproducible evidence. Keep desktop components in one Rust workspace. Target macOS, Linux and Windows where applicable; platform support must be demonstrated by tests.

## Development roadmap

1. Establish repository documentation (this pass).
2. Define interfaces, architecture, fixtures and minimal buildable scaffolding.
3. Implement and qualify the first milestone with executable positive and negative tests.

## Contributing

Use focused pull requests with tests and documented limitations. Do not claim support without execution evidence. Licensing and contribution policies will be established separately. Public visibility is not a license grant. Report suspected vulnerabilities privately to maintainers; a dedicated disclosure channel is pending. Never commit credentials or private source.
