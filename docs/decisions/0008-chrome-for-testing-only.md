# ADR 0008 — Chrome for Testing only

Date: 2026-12-10
Status: Accepted (implementation in working tree); supersedes the legacy distribution portion of ADR 0003.

## Context

The managed ChromeDriver store maintained separate legacy release discovery, URL generation, platform archive layouts and extraction logic for milestones through 114. Current Chrome versions use Chrome for Testing; the old live path had never been verified on an obsolete browser.

## Decision

The managed installer and lookup accept milestone 115 or newer. Use one typed release-selection policy for exact version, detected/requested milestone and stable fallback; use one platform layout and restrict downloads to the Chrome for Testing distribution bucket. Reject unsupported versions before store or network operations. Stable fallback respects the requested target platform.

## Alternatives and consequences

Keeping a parallel legacy resolver would preserve obsolete browser support at the cost of more validation and test paths. An unrelated browser transport replacement would not solve release-selection duplication. Existing modern installations remain eligible for digest-checked reuse; old cached binaries are neither migrated nor automatically deleted. Operators with an old browser must update it before using managed installation; this decision does not change independent explicit-driver policy. No changes are made to browser authentication, challenge handling, focus policy or prompt delivery.

## Verification

Injected manifests and archive fixtures cover modern selection, unsupported-milestone rejection before I/O, platform-specific stable selection, safe extraction, allowed URLs and existing store reuse. See [refactoring report](../REFACTORING_REPORT.md) for executed tests. Real desktop/browser fixtures are opt-in.
