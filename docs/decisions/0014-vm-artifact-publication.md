# ADR 0014 — One approved VM artifact publication path

- Date: 2026-12-10
- Status: Accepted

## Context

Direct base import, ISO import, installer promotion and snapshot promotion created metadata and published artifacts through different paths. Some reserved a final directory before completing the disk; older promotion code recovered stale empty directories automatically. Cancellation or failure could leave a reserved name.

## Decision

Use one `artifact_store::ArtifactStage` for the four operations. Create a unique owned staging directory, copy/hash or convert/hash there, validate standalone QCOW2 bases, sync the disk and manifest, make artifacts read-only, and rename the complete directory into the inventory. Drop cleans only the known unpublished files in that stage. An existing name, including an empty directory, fails closed rather than triggering legacy recovery. Store layout and manifest schemas stay unchanged.

## Alternatives and consequences

Adding cleanup to each producer would retain four inconsistent ownership paths. A generalized persistence framework or a new database is unnecessary. Existing store leases and backend command locks remain in effect; cooperative producers racing on one name cannot overwrite the published nonempty directory. This is atomic visibility of a complete directory under the owned store, not a crash-durability or hostile external-writer guarantee. Unexpected interruption can leave private staging debris; inspect it locally rather than recursively clearing unknown files. Hyper-V imported bases now also receive the read-only attribute; native Windows execution still needs verification.

## Verification

Staging cleanup, retry, duplicate-name/late conflict and oversized-copy tests, existing QEMU import/snapshot/ISO tests, cross-compiled Windows targets. Existing data are not migrated, rewritten or removed. See `novagpt-vm/src/artifact_store.rs`.
