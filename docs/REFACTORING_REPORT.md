# Deep refactoring report — 2026-12-10

## Baseline and scope

Baseline: `593941b`, NovaGPT 0.7.2, clean `main`. Seven Rust crates, approximately 44,431 Rust source lines including in-module tests. This is a staged, evidence-based whole-workspace pass, not an assertion that every possible design improvement has been exhausted. Four read-only subagents explored the core/MCP, browser/agents, VM/CLI, and operations areas. Their reports were advisory, partially limited by tool access, and checked against the actual source before changes. A fifth read-only reviewer was assigned the implementation diff, but its browser response timed out before it returned findings; the waiting worker was cancelled without replay. That initial independent final review did not finish. In the continuation, reviewer agent-059e34db returned a concrete read-only report on browser generation/teardown, mutable submission evidence, and shell/Git descendant ownership; the parent verified the issues and implemented targeted repairs. A later reviewer timed out in the existing live server without a report. The parent inspected the final changes and executed the gates directly.

Constraints: retain the official rmcp SDK, canonical explicit workspace scope, typed domain errors, guarded I/O, manual authentication and verification, isolated owned processes/VMs, no replay after uncertain submission, no changes to user data or other repositories. Obsolete compatibility paths may be deliberately removed. No new crates or version bump. The first wave added no dependencies; the continuation promotes existing locked dependencies and adds a Windows-only process ownership wrapper, documented in ADR 0009. No commit/push requested.

## Completed stages

| Stage | Finding and evidence | Decision / files | Verification |
| --- | --- | --- | --- |
| 1 — Core I/O | `read_file`, `grep`, literal search and mutation snapshots implemented inconsistent read limits; blind writes read the entire previous file, and replacement expanded before size checking. | `novagpt-core/src/fs_ops.rs`: one bounded regular-file reader, bounded mutation CAS, precomputed replacement size with overflow checks; blind writes do not read previous bytes. | 39 core tests, including oversized snapshots, expansion limits and exact-size boundary. |
| 2 — Modern driver distribution | Separate release parsers, URL generation, archive layouts and selection for old ChromeDriver; stable selection ignored an explicitly requested platform. | `novagpt-browser-driver/src/undetected/{install,manifest,platform}.rs`: typed selection shared by install and locate; Chrome for Testing 115+ only; one archive layout, narrower download allowlist. | 47 passed, 1 ignored in driver unit target; unsupported versions rejected before I/O, stable target override, URL denial and existing fixtures. ADR 0008. |
| 3 — MCP architecture | One 2,633-line file mixed schemas, tool dispatch, response mapping, HTTP, debug restart, and all optional capabilities. Response serialization was performed twice and could produce a successful error. Output paging erased workspace errors. | `novagpt-mcp/src/lib.rs` now 122 lines; new `workspace_tools.rs`, `browser_tools.rs`, `agent_tools.rs`, `vm_tools.rs`, `reply.rs`, `transport.rs`, `debug_restart.rs`. Compose official capability routers; one JSON value for structured and text responses; serialization errors fail closed. Preserve typed workspace errors. | 26 MCP unit and 2 public-host integration tests, CLI protocol and HTTP tests. |
| 4 — Authentication / CLI | Legacy query alias and per-workspace credential migration added obsolete branches and filesystem scanning/deletion to shared-token resolution. | `novagpt-mcp/src/transport.rs`, `novagpt-cli/src/{token,main}.rs`, `novagpt-cli/tests/http_token.rs`: current query key or bearer only; shared token only, retain interprocess locking and environment precedence. Old files are untouched. | Authentication fixture and 12 HTTP token integration tests, including old file and symlink isolation. ADR 0007. |
| 5 — Browser boundary | Dedicated manual browsing methods and DTOs were interleaved with worker submission and lifecycle in a 3,934-line module. | `novagpt-browser/src/browsing.rs` owns user-directed browsing and re-exported public DTOs; `lib.rs` retains shared lifecycle and worker policy. Existing URL/input checks preserved; no change to provider authentication or challenge behavior. | 49 browser unit/mock tests passed; real desktop test ignored by default. |
| 6 — Agent lifecycle | `cancel` and `finished` spawned tasks that survive RPC disconnection, but the manager tracked only worker tasks. Shutdown could miss terminal-entry cleanup. | `novagpt-agents/src/lib.rs`: explicitly owned worker and cleanup task registry, registration before releasing entry transition lock, close admission before joining, receipt independent of cleanup lifetime. `tests.rs`: disconnected-caller regression. | 48 agent tests passed, including new shutdown regression and existing callback/gate tests. |
| 7 — VM inventory | Listing and admission enumerated the same owned instances separately; listing loaded each manifest twice. Manifest size check preceded an unbounded read. | `novagpt-vm/src/lib.rs`: one bounded validated inventory, shared canonical parent check, use loaded record for status, capped manifest stream. | 56 VM tests, including inventory order, foreign entry/symlink denial, capacity and disposable QEMU fixtures. |
| 8 — Operations and documentation | Current development supervisor snapshots are actually used around builds, so the apparent dead helper is not dead. PR and release gates are short and have different platform/setup requirements. | Retain working supervisor and CI structure; update architecture, capability matrix, extension playbook, parity report, VM/subagent example and ADR index. | Python supervisor/virtual-display suite: 18 discovered, 16 passed, 2 skipped. Debug-restart CLI integration covered by workspace Rust suite. |

## Alternatives and deliberate boundaries

- A new protocol framework or generic service abstraction was rejected: the official rmcp router composition is sufficient and keeps one registration source.
- A generic filesystem abstraction across all crates was rejected: workspace policy, user-private credential files and owned VM manifests have distinct permissions, size limits and ownership semantics. Reuse within the owning boundary.
- Removing WebDriver entirely was rejected for this pass: it still owns session and tab creation; the existing exact-target observation path serves a different purpose. A rewrite needs local and live lifecycle evidence, not just fewer lines.
- No automatic data migration or removal of old credential files, old ChromeDriver caches, VM disks, browser profiles or sessions. The user can explicitly reconfigure current clients.
- Do not eliminate the development build snapshot helper: `script/dev.py` compares snapshots before/after builds and `script/test_dev.py` tests this.
- Preserve the separate generic embeddable agent runtime and workspace-aware coding manager; their feature and deployment boundaries are intentional.

## Continuation: all six residual audit workstreams

| Workstream | Implemented target and tests |
| --- | --- |
| 1 — Usage attribution | Workspace handlers account for the validated canonical workspace; workspace opening/reconnection and spawn use typed results; successful worker-specific operations use the worker's stored workspace ID. Unresolved IDs, failed callbacks and global operations are unscoped. No inferred conversation identity. Concurrent default/alternate read and rejected/global call fixture verifies attribution. |
| 2 — Browser generations | Driver epoch-conditional reconnect, permanent admission closure, retryable shutdown draining, shared creation/foreground/runtime order, and immutable per-call submission-attempt evidence. Preserve manual verification and no uncertain replay. Mock tests cover stale generation and cancelled shutdown; all three real disposable Chrome/niri tests passed. |
| 3 — VM lifecycle and storage | Extract `instance_store`, `hyperv_forks`, `qemu_forks`, `guest_ops`. Exclusive unique synced manifest stage, atomic no-clobber creation and replacement; reject redirected manifests, ignore incomplete stage on load and permit only recognized stage cleanup. QEMU child is registered before post-spawn await; bounded guest configuration and host command output before allocation. Tests cover exclusive creation, replacement, stale stage, symlinks, output limit and existing disposable QEMU scenarios. |
| 4 — Core paths/processes | `guarded_file` owns descriptor-relative Linux I/O, Windows non-delete-sharing ancestor handles and link/reparse checks; block sensitive aliases even with missing child, reject multiply linked files, apply CAS on same handle, isolate Git patch snapshots, stage import with no-clobber publication. `process_output` owns shared Bash/Git capture, Unix group cleanup and Windows Job Objects. Tests cover parent swap, hardlinks, concurrent stale CAS, bounded output and descendant timeout/cancellation; Windows-specific tests cross-compiled. |
| 5 — CLI/TUI composition | `server_runtime` owns common audit/usage/agent configuration; local commands don't acquire server metadata ownership. Chrome precedence is explicit CLI, environment, saved setting, discovery. TUI shares one lazy browser acquisition with session history and startup, with bounded owner-specific cleanup. Tests cover precedence, disabled services, opt-in telemetry, concurrent acquisition and VM store ownership. |
| 6 — Release/CI | PR and release call one `.github/workflows/verify.yml` workflow on Linux x64, Linux ARM64 and Windows x64, with shared locked Rust gates, supervisor tests, Windows installer check and Linux-only Xvfb wrapper tests. Preserve separate platform-specific packaging. YAML parsed locally; hosted CI not executed. |

### Residual boundaries (verification, not an unstarted refactor)

Linux uses `openat2` and requires a supporting kernel; no unchecked fallback. Windows and macOS native execution was unavailable; Windows code and test targets were cross-checked with cargo-xwin, but actual Job Object and filesystem sharing behavior must be tested natively. External writers, privileged mount manipulation, deliberately detached processes, WSL guests, crash-atomic multi-file transactions and QEMU process identity if the host crashes before manifest publication remain outside the guarantees. The new browser owner cannot be resurrected after shutdown; create a fresh owner. Live authenticated ChatGPT send/verification and real Hyper-V are not established by loopback fixtures. No production profile, VM, external service, or credential was modified for tests. See [ADR 0009](decisions/0009-guarded-io-and-command-ownership.md) and [ADR 0010](decisions/0010-browser-owner-generation.md).

## Executed verification

Linux, Rust/Cargo 1.100.0. Baseline formatting, check and strict Clippy passed. Initial full test attempt timed out while building; later complete run succeeded. During implementation the initial router extraction failed to compile because generated router methods were private across modules; fixed with rmcp's explicit `vis = "pub(super)"` option before the green run.

First-wave source checks (historical):

- `cargo fmt --all -- --check`: passed.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed.
- `cargo check --workspace --locked`: passed.
- `cargo test --workspace --locked --no-run`: passed.
- `cargo test --workspace --locked --quiet`: 389 passed, 0 failed, 3 ignored; exit 0. A test emitted a non-fatal process-already-exited warning. The ignored targets include real managed Chrome/adapter tests and a driver unit target requiring a live environment.
- `python3 -m unittest discover -s script -p 'test_*.py'`: 16 passed, 2 skipped (18 discovered).
- `git diff --check`: passed at the source-review checkpoint and after documentation updates.

### Continuation final verification

Linux, Rust 1.100.0, installed Chrome 156.0.8078.47. All commands below were executed in the actual laptop workspace.

- `cargo fmt --all -- --check`: passed.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: passed.
- `cargo check --workspace --locked`: passed.
- `cargo test --workspace --locked --quiet`: 401 passed, 0 failed, 3 ignored in the default suite (all three run separately). Exit 0; a non-fatal already-exited-process warning remains.
- `NOVAGPT_REAL_CHROMEDRIVER=1 cargo test -p novagpt-browser-driver --locked --features test-support --test real_chromedriver -- --ignored --nocapture`: passed, including profile reuse, tab isolation, reconnect and Chrome crash recovery.
- `cargo test -p novagpt-browser --locked --test real_browser -- --ignored --nocapture`: passed, loopback browsing and physical input.
- `cargo test -p novagpt-browser-driver --locked --features test-support real_niri_focus_remains_elsewhere_during_concurrent_background_input -- --ignored --nocapture`: passed, exact-target background isolation and focus.
- `python3 -m unittest discover -s script -p 'test_*.py'`: 16 passed, 2 skipped (18 discovered).
- `cargo xwin check --workspace --all-targets --locked --target x86_64-pc-windows-msvc`: passed without warnings, including Windows-specific test compilation. Native execution not performed.
- `cargo check --release --workspace --locked`: passed; this is a release-profile check, not a packaged release build.
- The three workflow YAML files parsed using isolated offline PyYAML. Native GitHub Actions runners were not invoked.
- Fixed intermediate compilation regressions: TUI non-Send error across cleanup await, guest-status visibility on Windows after module extraction, and an omitted UUID import. All were corrected before final gates.

The active MCP process was not restarted; isolated debug-restart fixtures ran in the Rust and Python suites. A final independent reviewer entered uncertain response waiting on the preexisting server and did not return a report; no replay. The first continuation reviewer did return findings. Changes remain uncommitted. The Git index changed concurrently during this pass; the parent did not stage, unstage, commit or push, and preserved the existing index for user review.

## Compatibility and adoption

Regenerate connectors using `novagpt_token` (or bearer auth) if they used the old alias. Existing shared tokens remain valid; obsolete-only profiles generate a new shared token without modifying old files. Use current Chrome (milestone 115+) for managed driver installation. The pretty JSON response's object-key order is not a contract; structured semantics remain the same. Oversized mutation snapshots now fail with the existing limit error instead of being read unboundedly. Unknown workspace output paging now reports the canonical workspace error. Cancellation/completion after the task registry is closed returns the shutdown error. Linux requires openat2; guarded tools deny hardlinks and unsafe Windows path components. The browser owner's shutdown is terminal. Windows managed commands use Job Objects. The usage report can contain unscoped global calls instead of attributing them to the default root. See ADRs [0007](decisions/0007-retire-legacy-transport-credentials.md) and [0008](decisions/0008-chrome-for-testing-only.md).
