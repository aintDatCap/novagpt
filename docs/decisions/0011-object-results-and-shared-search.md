# ADR 0011 — One current MCP search and JSON result contract

- Date: 2026-12-10
- Status: Accepted

## Context

Literal search materialized a tree and used an independent text matcher while regex grep had an ignore-aware line engine. Successful list results also depended on rmcp's treatment of non-object structured content (the previous test accepted both incompatible representations).

## Decision

Keep literal and regex tool names as distinct user intents; compile them with the same guarded line-search engine. Respect ignore rules, prune blocked directories, reject binary/non-UTF-8 snapshots, and enforce the existing regex bounds for both. Normalize successful JSON results at the MCP reply boundary: objects unchanged, arrays in an `items` object, other values in a `value` object. The JSON text and structured content agree. No legacy response fallback.

## Alternatives and consequences

Keeping both walkers or a per-tool serializer repeats policy; merging tool names would remove useful distinct literal and regex intent without further engine simplification. Literal search intentionally stops returning ignored/hidden matches. Both patterns must be nonempty and at most 4096 bytes; patterns are single-line. Consumers expecting a raw array or a text-only array must read `structuredContent.items`. No on-disk migration or authorization change.

## Verification

Core literal metacharacter, binary, hidden, ignore, CRLF and result-limit tests; existing regex and guard tests; reply normalization tests; strict stdio structured/text parity. See `novagpt-core/src/fs_ops.rs`, `novagpt-mcp/src/reply.rs` and `novagpt-cli/tests/protocol.rs`.
