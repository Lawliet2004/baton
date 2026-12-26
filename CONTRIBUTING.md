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

## Releasing

1. Set the version in `Cargo.toml`, run `cargo check`, and update `CHANGELOG.md`.
2. Push to `main` and wait for CI.
3. Rehearse: `gh workflow run release.yml`. This builds and tests, but publishes nothing.
4. Publish: `git tag -a v1.2.3 -m "Baton 1.2.3" && git push origin v1.2.3`.
