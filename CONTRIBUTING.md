# Contributing

Run these before opening a pull request. CI runs them on Linux and Windows.

```
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

- Tests use temporary Git repos, not mocks. On Windows they need the `sh` that
  comes with Git on the PATH.
- Code outside tests must not use `unwrap`, `expect` or `unsafe`.
- Keep dependencies few, and say in `Cargo.toml` why each one is needed.
- There are five MCP tools on purpose, because each one costs every agent context.
- Changing the database tables needs a new `SCHEMA_VERSION` and a migration.

Contributions are licensed under MIT and Apache-2.0, like the project.
