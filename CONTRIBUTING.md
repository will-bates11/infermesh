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
- Run `cargo clippy --all-targets --all-features -- -D warnings` and fix all warnings before submitting.
- Do not add `#[allow(...)]` attributes to suppress clippy lints without discussion.
- Keep comments minimal. Comments should explain *why*, not *what*.
- Do not use the em dash character (U+2014) in committed content. Use commas, colons, semicolons, parentheses, or hyphens. The validation gate rejects it.

---

## Tests

Run the full test suite:

```bash
cargo test
```

Some integration tests start real network listeners; they use ephemeral ports and do not require Ollama to be running. The full suite (`cargo test`) runs without any external services.

---

## Local Validation

`./scripts/local-gate.sh` runs everything CI runs, plus the repository checks CI does not cover. Run it before committing:

```bash
./scripts/local-gate.sh
```

It runs every step to completion rather than stopping at the first failure, prints a pass/skip/fail summary, and exits non-zero if any step failed.

**The local gate is the authority whenever hosted CI is unavailable.** A hosted run that did not execute says nothing about a change; a gate run does. For that to hold, the two checks that protect something no other step covers are required: the advisory audit and the MSRV check fail the run when `cargo-audit` or the MSRV toolchain is not installed, and print the command that installs it. On a machine that cannot have them, `./scripts/local-gate.sh --allow-skips` reports them as skipped instead. A gate run with skipped steps is not a complete validation and should not be the last one before a push.

The Windows cross-check and the dashboard tests are skipped with a message when their tools are absent, and the cross-check is always skipped on a Windows host, where the test step runs the `cfg(windows)` code directly.

| Step | Mirrors |
|------|---------|
| `cargo fmt --all -- --check` | CI `lint` |
| `cargo clippy --all-targets --all-features -- -D warnings` | CI `lint` |
| `cargo +<MSRV> check --workspace` | CI `msrv` (version read from `rust-version` in `Cargo.toml`) |
| `cargo test --all` | CI `test`, host platform only |
| `cargo build --release` | CI `test` |
| `cargo check --workspace --all-targets --target x86_64-pc-windows-gnu` | stands in for CI's Windows leg |
| `cargo audit` | CI `audit` |
| dashboard markdown tests | not in CI |
| release asset names | not in CI |
| em dash scan | not in CI |

Required tooling (the gate fails without it unless `--allow-skips` is passed):

```bash
rustup toolchain install 1.88                 # MSRV check
cargo install --locked cargo-audit            # advisory scan
```

Optional tooling, each skipped with a message when absent:

```bash
rustup target add x86_64-pc-windows-gnu       # Windows cross-check (Linux hosts)
sudo apt-get install mingw-w64                # C toolchain the cross-check needs
```

Node.js is needed for the dashboard markdown tests. On Windows, run the gate from Git Bash.

### What it cannot cover

CI runs the test suite on Linux, Windows, and macOS runners; the gate executes tests on the host only. Whatever the host, at least one of the three platforms is type-checked at most and one is not covered at all, so a change to platform-specific code (the data-directory lock, the self-update binary swap, identity key permissions, signal handling) is not fully validated until hosted CI has run it.

For Windows it substitutes a cross-compiled `cargo check`, which type-checks the `cfg(windows)` code (the self-update backup-and-swap path, the identity key ACL hardening) but does not run it. Note this targets `windows-gnu` while CI uses `windows-msvc`, so the ABI differs even though the same `cfg(windows)` branches are compiled.

For macOS there is no substitute: `ring` and `aws-lc-sys` need the Apple SDK, so an Apple target cannot even be checked on Linux. The only macOS-specific code is `current_asset_name()` in `self_update.rs`, and the release asset name step covers exactly that: it extracts the asset names the updater expects and the names `release.yml` uploads, and fails if they disagree. Nothing else links those two lists, so a rename or a new target could otherwise break self-update on a platform that still builds fine.

---

## Commit Guidelines

Commit message format:

```
<type>: <short summary>

<optional body>
```

Types: `feat`, `fix`, `docs`, `refactor`, `test`, `ci`, `chore`.

Keep the summary under 72 characters. The body is optional and should explain *why* the change was made.

---

## Pull Request Process

1. Fork the repository and create a branch from `main`.
2. Make your changes, ensuring `cargo fmt`, `cargo clippy --all-targets --all-features -- -D warnings`, and `cargo test` all pass.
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
