# browserctl — Agent Guidelines

> **Source of truth** for all contributors and AI agents working on this project.

## Self-review and PR review

- Keep `CLAUDE.md` as the single import `@AGENTS.md`. Put repository instructions in `AGENTS.md`.
- Review the complete diff once, fix findings, and run all applicable checks before the first push.
- Do not start a separate local review agent or a CLI review loop.

## Project Overview

**browserctl** is a standalone browser automation engine, MCP server, and CLI built in Rust (edition 2024, MSRV 1.95).

### Workspace Layout

- `crates/browserctl-protocol` — Wire types for browser automation, commands, semantic snapshots, network/audit records, and remote browser targets
- `crates/browserctl-core` — Runtime-independent CDP, WebDriver BiDi, and Safari automation with bounded frame delivery and optional AV1 video capture (`video-capture`)
- `crates/browserctl-control` — Shared browser ownership, discovery, request queues, remote slot management, and audit storage
- `crates/browserctl-mcp` — MCP server (`browserctl-mcp`) for audited control of browser panels and standalone browsers
- `crates/browserctl-cli` — CLI (`browserctl`) for durable JSON plans, standalone/connected MCP servers, and persistent profile hosts

## Validation

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --lib --bins -- -D warnings -D clippy::unwrap_used -D clippy::expect_used
RUSTFLAGS="-D warnings" cargo nextest run --workspace
```

On x86_64, AV1 video encoding (`video-capture`) requires `nasm` on `PATH`.

## Code Quality Bar

- `#![forbid(unsafe_code)]` on all crates.
- Self-documenting code preferred over comments; add comments only for invariants, non-obvious tradeoffs, or safety contracts.
- Typed error enums (`thiserror`) — no `Box<dyn Error>`, `.unwrap()`, or `.expect()` in library or binary runtime code.
- Prefer `unwrap_or_else(std::sync::PoisonError::into_inner)` for poisoned mutex recovery.
- Keep modules single-purpose; split files around ~600 lines and keep inline `#[cfg(test)]` modules at the end of the file.
- Fix clippy/rustc warnings instead of suppressing them; do not use `#[allow(clippy::too_many_lines)]`.

## Commit and PR Guidelines

- Concise imperative messages, optionally scoped (`feat(mcp):`, `fix(cdp):`, `ci:`).
- One logical change per commit; squash-merge pull requests.
- No assistant attribution anywhere in repository history (`Co-authored-by`, session links, tool or vendor identifiers).
