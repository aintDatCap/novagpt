# ADR 0009 — Guarded file handles and owned command processes

- Status: Accepted
- Date: 2026-12-10

## Context

Separate path validation and pathname-based I/O let external directory replacement redirect a later open. CAS checks and truncation used different handles. Shell and Git captured bounded output but only terminated the direct child; descendants could retain pipes after timeout or cancellation.

## Decision

Keep workspace policy in core. Canonicalize and validate selected roots and blocked components, then open regular files via the platform boundary. Linux uses rustix `openat2` relative to a root descriptor and rejects symlinks after canonical resolution. Windows opens canonical ancestor directories without delete sharing, rejects reparse points, device/ADS/ambiguous names, and uses safe handle queries to deny multiply linked files. Unix also denies multiple links. Read/edit CAS operates on one file handle, imports publish from a staged sibling with no-clobber semantics, and Git patches operate on private snapshots before guarded CAS. Linux requires `openat2`; no unchecked fallback.

Share bounded shell/Git capture. On Unix create a private process group and terminate it on timeout/cancellation while the leader is unreaped. On Windows create a Job Object and assign the suspended child before it can execute, with kill-on-close ownership. Do not equate transport cancellation with a guarantee against deliberately detached processes, WSL or arbitrary OS side effects.

## Alternatives and dependency review

Path-only revalidation remains vulnerable to check/use races. A new cross-crate filesystem framework would mix workspace policy with private profile/VM ownership. Raw platform FFI would introduce unsafe Rust in NovaGPT, contrary to repository policy. Use narrow safe APIs instead:

- `rustix 1.1.5`: already locked transitively, direct Unix dependency for file descriptors and process groups.
- `tempfile 3`: existing locked development dependency promoted for private snapshot and staging operations.
- `winapi-util 0.1.11`: already locked by the ignore walker, direct Windows dependency for file information/link counts.
- `process-wrap 10.0.2`: new Windows-only dependency with only tokio1, job-object and kill-on-drop enabled. Upstream declares Rust 1.87 MSRV and MIT/Apache-2.0 licensing. Local source review confirmed suspended-process assignment, termination on setup failure and kill-on-close ownership; no raw FFI added to NovaGPT. Lockfile also adds the Windows bindings it requires. Native Windows execution remains required.

## Consequences

Hard links are deliberately unsupported in guarded regular-file tools; Linux pre-5.6 or restricted kernels without openat2 fail closed. Process-tree behavior is bounded but host shell and Git are not an OS sandbox. The current design does not claim complete protection against privileged mount changes, arbitrary concurrent writes, all filesystem semantics or crash-atomic multi-file transactions. Windows tests cover reserved names, reparse/handle behavior and Job Object cancellation in native CI; Linux has disposable symlink-swap, hardlink, CAS, and descendant tests. macOS has final-handle checks but does not claim Linux-equivalent ancestor protection.

Related: [architecture](../ARCHITECTURE.md), [quality gates](../QUALITY_GATES.md), `novagpt-core/src/guarded_file.rs`, `process_output.rs`.
