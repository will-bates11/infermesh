# Contributing to InferMesh

Thank you for your interest in contributing! This document covers how to set up a development environment, run tests, and submit changes.

---

## Prerequisites

- [Rust](https://rustup.rs/) (stable toolchain, edition 2024, MSRV 1.88)
- [Ollama](https://ollama.com/): optional, only for manually exercising inference against a real backend

The toolchain is pinned in `rust-toolchain.toml` (`channel = "stable"`), so
`rustup` selects the correct toolchain automatically when you build in the
repo, no manual `rustup override` is needed.

---

## Building

```bash
git clone https://github.com/will-bates11/infermesh.git
cd infermesh
cargo build
```

The debug binary is at `target/debug/infermesh`. For a release build:

```bash
cargo build --release
```

---

## Code Style

- Run `cargo fmt` before committing. PRs with unformatted code will fail CI.
- Run `cargo clippy -- -D warnings` and fix all warnings before submitting.
- Do not add `#[allow(...)]` attributes to suppress clippy lints without discussion.
- Keep comments minimal. Comments should explain *why*, not *what*.

---

## Tests

Run the full test suite:

```bash
cargo test
```

Some integration tests start real network listeners; they use ephemeral ports and do not require Ollama to be running. The full suite (`cargo test`) runs without any external services.

---

## Commit Guidelines

Commit message format:

```
<type>: <short summary>

<optional body>
```

Types: `feat`, `fix`, `docs`, `refactor`, `test`, `chore`.

Keep the summary under 72 characters. The body is optional and should explain *why* the change was made.

---

## Pull Request Process

1. Fork the repository and create a branch from `main`.
2. Make your changes, ensuring `cargo fmt`, `cargo clippy -- -D warnings`, and `cargo test` all pass.
3. Open a pull request against `main` with a clear description of the change and motivation.
4. Respond to review feedback promptly. Stale PRs may be closed after 30 days of inactivity.

---

## Crate Layout

| Crate | Purpose |
|-------|---------|
| `infermesh-cli` | Binary, HTTP proxy, CLI commands |
| `infermesh-core` | Shared types: OpenAI types, Ollama types, config, translation |
| `infermesh-net` | QUIC mesh networking, routing, peer management |
| `infermesh-crypto` | Ed25519 identity, TLS certs, invite codes |

---

## License

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE).
