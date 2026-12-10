# NovaGPT deep refactoring — second wave

Date: 2026-12-10. Baseline: clean main at `3d10ea9` (version 0.7.2), after the work documented in [the previous report](REFACTORING_REPORT.md). This report attributes only the new working-tree changes to this wave. The goal is subtractive architectural convergence, not preservation of obsolete implementation paths or cosmetic file splitting.

## Requirements-first target

One multi-client Rust MCP server using the official SDK; explicit canonical workspace scope; bounded and guarded I/O and process execution; stable typed tool results; optional owned browser, workers and VM backends; private per-user settings; manual authentication and no replay after possible submission. Preserve user data and permission/ownership boundaries. Legacy interfaces may be retired without fallback. No version bump, commit, push or live-server restart was requested.

The minimal adequate owners are: core for guarded workspace data, MCP reply boundary for protocol shape, agent entry for worker state, one settings editor for CLI/TUI preferences, driver for Chrome wire transport with authorization in adapters, and one artifact publisher for VM storage. Existing separate hypervisor implementations and browser policy are required rather than accidental duplication.

## Completed stages and evidence

| Stage | Before / evidence | Replacement / deletion | Verification |
| --- | --- | --- | --- |
| 1 — Core search | `fs_ops.rs` literal search materialized a tree, separately loaded UTF-8 files and matched substrings; regex path had its own ignore rules. | One guarded ignore-aware walker and line matcher; fixed-string or regex compilation is the only mode distinction; blocked directories pruned; both enforce the same search limits. | Literal metacharacters, CRLF, ignored/hidden/binary paths and result bounds; existing regex and file guards. |
| 2 — Worker lifecycle | `AgentInfo.epoch` and `Entry.epoch` mirrored each other; watch channels cloned whole mutable agent snapshots; old `capability_status` reported a constant; completion output was visible while cleanup was still active. | Canonical entry/epoch, unit change notifications, subscribe-before-snapshot waits, consistent result/state publication after cleanup, no status placeholder. One capacity check under the shared admission gate; no second capacity branch after VM acquisition. | Existing worker/cancellation/follow-up/activity tests, cleanup regression checks for result invisibility until completion, absence of retired field. |
| 3 — MCP contract | `reply.rs` could hand non-object structured content to rmcp; stdio regression accepted either array or text-only fallback. | Normalize success once: objects unchanged, arrays under `items`, other values under `value`; structured and text JSON agree. No SDK-version fallback. | Reply tests for arrays, empty lists, null and object; strict protocol assertion. |
| 4 — CLI/TUI | Obsolete `--novagpt-source` and project-local importer; import preview, operation/effect, state and translations; fake wizard steps with same editor; numeric settings identities and truncated row slices. | Remove importer and wizard state. One exhaustive `Setting` enum/order for regular and setup modes, direct save/launcher install; discard now reachable in both. Retain private profile and unknown-field preservation. | Shared-row navigation/discard test, settings roundtrip with dynamic ngrok, setup save, failure, locale and autostart tests. |
| 5 — Browser/driver | Read-only bridge duplicated target lookup, endpoint validation and WebSocket reply parsing; target list body was capped after allocation. Driver HTTP readers also repeated streaming logic. | Shared `CdpEndpoint`, exact-target WebSocket validation/loopback normalization, bounded frame/message and streamed HTTP response readers. Keep worker target identity and bridge origin authorization in their adapters. WebSocket/futures dependencies become test-only in browser crate. | Loopback mock tests, wrong target/port/host and oversized chunked-list tests, real managed driver and adapter tests, real niri focus test. |
| 6 — VM artifact ownership | Import image, import ISO, installer promotion and snapshot promotion each created/published disk and metadata separately, some in final destination directories; old promotion automatically removed empty destination dirs. | One `artifact_store::ArtifactStage` for four producers, streaming copy/hash or conversion/hash, common QCOW2 validation, read-only artifacts, synced disk and manifest, complete directory publication and owned-file-only cleanup. Remove legacy empty-dir recovery. | New stage cleanup/retry, late collision/no-clobber and bounded copy tests; existing ISO/QEMU/snapshot tests; Windows target cross-check. |

## Alternative architectures and exclusions

- A direct-CDP-only managed browser would replace independent session/tab lifecycle and recovery behavior. The concrete duplicate was the wire transport, now unified; WebDriver remains the lifecycle owner. Authorization of an externally opened tab cannot be merged with ownership of managed Chrome.
- QEMU and Hyper-V have distinct process, storage and guest-control capabilities. Consolidating disk publication is useful; merging unrelated platform control flows would obscure their distinct invariants. Persistent libvirt domains remain separate from disposable forks.
- The existing official SDK, guarded file handles, process ownership, browser-generation locks, audit retention, VM instance manifests and common runtime composition were already redesigned in the baseline. No parallel replacement was introduced.
- The previous worker capability handshake was already retired in the baseline; this wave removes its remaining constant field, not authenticated mutation/probe permissions.
- The old local settings file and historical empty artifact directories are not migrated or deleted. Existing user preferences, sessions, tokens, approved images and repositories are untouched. Preserving unknown keys in current settings protects user data, rather than maintaining an alternative legacy runtime.
- The independent requirements-first explorer was dispatched through the NovaGPT subagent system and returned a partial review. It could read documentation but reported that source-access tool calls were blocked. No claimed source finding or test result from that worker is treated as verified. Parent inspected and edited the actual workspace. The six selected stages are complete; an exhaustive proof that no further refactoring exists is not possible.

## Independent simplification measurement

Measured with `git ls-files 'crates/*/src/*.rs'` at HEAD and with tracked plus untracked nonignored Rust source files in the current tree. Physical line counts include comments/blank lines. To estimate test vs production separately, files named tests.rs and the suffix from a top-level `#[cfg(test)] mod tests {` are counted as test regions. This is a consistent heuristic, not Rust AST classification; isolated test items and unusual module layouts may be included in the non-test region. Integration tests outside src are excluded from these numbers.

| Metric | Baseline | Current | Delta |
| --- | ---: | ---: | ---: |
| Rust source lines, including embedded tests | 46,016 | 45,706 | -310 |
| Non-test regions (estimated) | 33,196 | 32,907 | -289 |
| Embedded test regions (estimated) | 12,820 | 12,799 | -21 |

No new crate or external dependency; Cargo.lock unchanged. The new shared VM artifact module is included in current counts. The reduction in duplicated owners and execution paths matters more than physical LOC. Twenty-eight previously tracked implementation/test/manifest files changed plus one new implementation file before documentation.

## Intentional compatibility changes

- `search` respects ignore/hidden-path rules and the same 1..4096-byte single-line pattern limits as `grep`.
- Array success results now use `structuredContent.items`; scalar/null successes use `structuredContent.value`. Text content contains the same object. Consumers must not parse old raw arrays.
- `capability_status` is absent; the existing authenticated probe and mutation tools remain.
- `--novagpt-source` is removed; use current Settings. Setup and normal mode use the same rows. No fake next/back stages.
- Shared CDP command deadline is 15 seconds (bridge was 8). Listing is capped at 128 KiB and WebSocket messages/frames at 1 MiB. Policy checks remain distinct and fixed bridge evaluation rechecks origin.
- Artifact destinations with existing names, including empty directories, are rejected. Hyper-V imported disks also become read-only. Store layout and manifest schemas remain unchanged. No crash-atomic durability or adversarial external-writer guarantee.

## Final verification

Executed on the connected Linux workspace after the final code changes:
- `cargo fmt --all -- --check`: passed.
- `cargo check --workspace --locked --offline`: passed.
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`: passed.
- `cargo test --workspace --locked --offline --quiet`: 404 passed, 0 failed, 3 ignored opt-in Chrome tests. Earlier 20-second runs timed out during compilation; longer run exited zero. One harmless "No such process" cleanup diagnostic was printed by the CLI suite; all tests still passed.
- The three ignored tests were each run separately and passed: real managed ChromeDriver lifecycle/reconnect/screenshot, real browser adapter browsing, and real niri background focus/concurrent input. Disposable profiles and fixture pages, not an authenticated user account.
- `cargo xwin check --workspace --all-targets --locked --offline --target x86_64-pc-windows-msvc`: passed, including Windows-specific test compilation. Plain Cargo cross-check failed due to the absent MSVC lib.exe for ring/zstd; cargo-xwin supplied the correct toolchain.
- `python3 -m unittest discover -s script -p 'test_*.py'`: 16 passed, 2 skipped (18 executed/discovered), zero failures.
- `git diff --check`: passed.

This establishes tested behavior and simplification independently, not native Windows/Hyper-V or authenticated ChatGPT/ngrok end-to-end certification. No restart of the live connector was necessary: source tests, disposable browser fixtures, and supervisor tests avoid disrupting the active server. Changes are in the working tree; version remains 0.7.2. No commit/push performed.

## Decisions and rollback

[ADR 0011](decisions/0011-object-results-and-shared-search.md), [ADR 0012](decisions/0012-single-settings-editor.md), [ADR 0013](decisions/0013-shared-cdp-transport.md), [ADR 0014](decisions/0014-vm-artifact-publication.md) record the new boundaries. See [architecture](ARCHITECTURE.md), [TUI setup](TUI_SETUP.md), [VM/subagents](VM_AND_SUBAGENTS.md), [capabilities](CAPABILITIES.md) and [extension playbook](EXTENSION_PLAYBOOK.md) for updated contracts. The unchanged baseline commit is the rollback reference; review or save the working-tree diff before any rollback. No destructive rollback has been executed.
