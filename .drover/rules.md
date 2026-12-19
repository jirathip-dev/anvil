# Anvil Engineering Rules

- Zero `unsafe` code (`unsafe_code = "forbid"`).
- Zero `unwrap()`, `expect()`, `panic!()`, or `todo!()` in production or tests.
- Every PR targets `staging`, never `main`.
- Keep Anvil strictly headless: bare git + SQLite tracker + REST/SSE + Git Smart HTTP + MCP + outbound webhooks. No custom web UI.
- Never leak tokens or credentials in git configs, URLs, or process arguments.
