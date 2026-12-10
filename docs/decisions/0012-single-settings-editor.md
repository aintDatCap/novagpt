# ADR 0012 — One private settings editor

- Date: 2026-12-10
- Status: Accepted

## Context

Settings are per OS user. The separate workspace importer parsed an obsolete project-local configuration and the setup step counter changed headings rather than the editable rows. Integer row indices duplicated the setting identity across actions, labels, values and help; inconsistent slice lengths hid the discard action.

## Decision

Remove `--novagpt-source`, the old importer, import preview/effects and synthetic step counter. Both regular Settings and `--setup` use the same exhaustive typed setting identity and order. Setup still saves and installs the launcher with confirmation and never automatically starts MCP/ngrok. The persisted per-user profile, unknown-field preservation and existing authorization controls remain intact.

## Alternatives and consequences

A real multi-step wizard would add a second editor lifecycle without a requirement for it. Keeping the importer would maintain a superseded settings source. Enter desired connection values directly in Settings instead. Obsolete workspace-local files are not accessed, rewritten or deleted; no migration is performed. Existing per-user preferences do not need migration.

## Verification

Navigation, discard, localized render, save/failure and all autostart combinations are covered by CLI/TUI tests. See `novagpt-cli/src/tui/model.rs`, `tui/render.rs`, `settings.rs` and the TUI setup guide.
