# ADR 0007 — Retire legacy transport credentials

Date: 2026-12-10
Status: Accepted (implementation in working tree)

## Context

HTTP previously accepted both `novagpt_token` and the former `codexpro_token` query key. The CLI also scanned historical per-workspace credential files on every shared-token resolution and could migrate or delete them. The current product uses one token per OS user; retaining two credential formats increases the state space and makes obsolete files affect startup.

## Decision

Accept only the current query key or the bearer header. Preserve duplicate-current-key and conflicting-header/query rejection, constant-time comparison, URI scrubbing, private token permissions, explicit environment precedence and the existing interprocess lock. Resolve or explicitly set only `http.token`. Never read, adopt or delete historical workspace-specific tokens automatically.

## Alternatives and consequences

Continuing migration would preserve old connector URLs but retain extra authentication and filesystem paths. Automatic deletion would risk user data. The chosen design removes both paths and leaves old files untouched. An existing shared token remains valid. Users with an old query-key connector must regenerate its private URL with the current CLI; users who only have obsolete token files obtain a fresh shared token and must update clients. Do not copy secrets into Git or logs. Rollback to the old binary restores the old migration behavior and must be considered before using it on a profile containing obsolete files.

## Verification

New authentication and CLI fixtures verify old-key denial, current bearer/query acceptance, duplicate and conflict denial, old-file isolation including symlinks, and concurrent shared-token initialization. See [refactoring report](../REFACTORING_REPORT.md) for actual test results. Windows runtime verification remains required.
