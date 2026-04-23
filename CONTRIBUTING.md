# Contributing to MeshGPU

Thank you for your interest in contributing! This document covers how to set up a development environment, run tests, and submit changes.

---

## Prerequisites

- [Rust](https://rustup.rs/) (nightly toolchain, edition 2024)
- [Ollama](https://ollama.com/) for integration tests that require inference
- Git with DCO sign-off support (`git commit -s`)

Install the nightly toolchain if you don't already have it:

```bash
rustup toolchain install nightly
rustup override set nightly
```

---

## Building

```bash
git clone https://github.com/your-org/meshgpu.git
cd meshgpu
cargo build
```

The debug binary is at `target/debug/meshgpu`. For a release build:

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

Some integration tests start real network listeners; they use ephemeral ports and do not require Ollama to be running.

Tests that require Ollama are gated by `#[ignore]` and must be run explicitly:

```bash
cargo test -- --ignored
```

---

## Commit Guidelines

All commits must be signed off with a DCO sign-off:

```bash
git commit -s -m "feat: add my feature"
```

The sign-off certifies that you wrote the code and have the right to submit it under the project license. See the [Developer Certificate of Origin](https://developercertificate.org/).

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
| `meshgpu-cli` | Binary, HTTP proxy, CLI commands |
| `meshgpu-core` | Shared types: OpenAI types, Ollama types, config, translation |
| `meshgpu-net` | QUIC mesh networking, routing, peer management |
| `meshgpu-crypto` | Ed25519 identity, TLS certs, invite codes |

---

## License

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE).
