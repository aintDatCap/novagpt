# ADR 0013 — Shared bounded loopback CDP transport

- Date: 2026-12-10
- Status: Accepted

## Context

Managed worker background CDP and the read-only browser bridge independently listed targets, validated WebSocket URLs and decoded protocol responses. The list paths checked size only after reading an unknown-length response; WebDriver, browser health and download paths duplicated streaming limits.

## Decision

The driver owns `CdpEndpoint`, exact-target WebSocket validation, streaming HTTP bounds, frame/message limits and CDP request/reply handling. Both adapters share it. The worker's immutable target handle and the manual bridge's explicitly approved HTTPS origin remain separate policy boundaries. The bridge still exposes only bounded visible text and checks the origin inside the fixed evaluation expression; it gains no navigation or input permission. WebDriver remains responsible for managed session/tab lifecycle. HTTP response bounds are shared by driver downloads, health, target listing and W3C JSON replies.

## Alternatives and consequences

A direct-CDP-only replacement of managed WebDriver would require replacing independently tested session, tab lifecycle and reconnection behavior; it is not required to eliminate the duplicated transport. A second bridge WebSocket client has no distinct transport requirement. Canonical loopback IP connections are used even when Chrome advertises localhost. CDP target lists are capped at 128 KiB; replies at 1 MiB; shared command response deadline is 15 seconds (previous bridge deadline was 8). Arbitrary CDP or JS is not exposed as MCP tools.

## Verification

Loopback fixture, target mismatch and oversized chunked-list tests; existing origin checks; live disposable ChromeDriver and browser adapter fixtures; opt-in niri focus test. No authenticated ChatGPT account test is implied.
