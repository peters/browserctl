# browserctl

Standalone browser automation engine, MCP server, and CLI built in Rust.

## Crates

- `browserctl-protocol` — Wire types for browser automation, commands, semantic snapshots, network/audit records, and remote browser targets
- `browserctl-core` — Runtime-independent CDP, WebDriver BiDi, and Safari automation with bounded frame delivery and optional AV1 video capture
- `browserctl-control` — Shared browser ownership, discovery, request queues, remote slot management, and audit storage
- `browserctl-mcp` — MCP server (`browserctl-mcp`) for audited control of browser panels and standalone browsers
- `browserctl-cli` — CLI (`browserctl`) for running durable JSON plans, standalone/connected MCP servers, and persistent browser profile hosts

## Development

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```
