# ADR 0010 — Terminal browser ownership and generation-based recovery

- Status: Accepted
- Date: 2026-12-10

## Context

A serialized but unconditional driver reconnect invalidated healthy new generations. An adapter shutdown could clear its runtime before an in-flight creation published its page, and a recovery could resurrect a stopped owner. Looking up submission state only in the mutable page registry lost evidence when the page was closed.

## Decision

The driver owns a monotonic epoch and terminal stop state. Reconnect takes the epoch observed by the failing caller; a newer healthy generation is reused rather than replaced. Shutdown permanently closes admission and can be retried to drain remaining resources after cancellation. A new owner is required for a fresh service. The adapter orders creation, foreground and runtime locks consistently, signals page cancellation before draining, and preserves per-send submission evidence independently of mutable tab lookup. Retain the single bounded unsent-only retry, no retry after possible submission, and existing manual authentication/verification requirements.

TUI history reopening and server startup share one lazy browser slot; initialization and publication are serialized. CLI/TUI construct optional services through the same composition root. An unowned browser or external user profile is never adopted implicitly.

## Alternatives and consequences

A restartable boolean without generations cannot distinguish stale recovery from a current failure. Holding a global foreground lock throughout response polling would unnecessarily serialize independent workers. A second dedicated browser for history would compete for the profile lease. Instead, serialize ownership changes and foreground input, while ordinary background polling remains concurrent.

Deterministic tests cover stale generation, cancelled shutdown, foreground ordering, uncertain submission and manual verification. Disposable real Chrome 156 tests cover launch, reconnect, crash/relaunch, browsing and niri background focus. The live authenticated ChatGPT account and other OS runtime behavior are not inferred from these fixtures.

Related: [architecture](../ARCHITECTURE.md), `novagpt-browser-driver/src/undetected/managed.rs`, `novagpt-browser/src/lib.rs`, `novagpt-cli/src/server_runtime.rs`.
