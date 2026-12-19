# anvil rules

- Never use `unsafe`, `unwrap`, `expect`, `panic`, `todo`, `unimplemented`, `dbg!`, `as` conversions, or unchecked indexing in production code (enforced by: rust/clippy).
- Refuse merges into `main` or `master` unless `allow_main` is explicitly requested by an owner (enforced by: rust/test).
- Run leak checks on every public mirror push and keep all dependencies license-clean (enforced by: rust/deny).
- Keep all code formatted with `rustfmt.toml` (`max_width = 120`) (enforced by: rust/fmt).
