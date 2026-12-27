# Contributing

Thanks for your interest in paperline!

## License

By contributing, you agree that your contributions are licensed under
GPL-2.0-or-later, the same license as the project. See `LICENSE` and `NOTICE`.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- MSRV: 1.88 (CI checks it).
- Add `// SPDX-License-Identifier: GPL-2.0-or-later` to new `.rs` files.
- Keep changes focused; add tests for new behavior.
- For new backends/filters, see `docs/extending.md`.
- For non-Canon printers, add an example under `examples/` when possible.

## Release

Maintainers:

```sh
git tag vX.Y.Z
git push origin vX.Y.Z
```

The Release workflow builds aarch64/x86_64 packages and creates the GitHub
Release.
