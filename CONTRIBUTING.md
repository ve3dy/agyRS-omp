# Contributing to agyRS-omp

Thanks for your interest in contributing to `agyRS-omp`!

## Prerequisites

- **Rust** (stable toolchain, Edition 2024) with `clippy`
- **Node.js** `>= 18` (CI runs Node 22)
- **Antigravity CLI (`agy`)** and **Oh-My-Pi (`omp`)** — only needed for live end-to-end testing (all unit tests run offline without them)

## Local Setup

1. Fork and clone the repository:
   ```bash
   git clone https://github.com/ve3dy/agyRS-omp.git
   cd agyRS-omp
   ```
2. Build the Rust binary and run the full test suite:
   ```bash
   cargo build --release
   cargo clippy --all-targets -- -D warnings
   cargo test
   node --test plugin/index.test.js
   ```
3. Link the local checkout into OMP for interactive testing:
   ```bash
   omp plugin link .
   ```
   Or override the sidecar binary and state directory without affecting your live OMP config:
   ```bash
   AGYRS_OMP_BIN=./target/release/agyrs-omp \
   AGYRS_OMP_STATE_DIR=/tmp/agyrs-omp-dev \
   AGYRS_OMP_LOG=debug \
   AGYRS_OMP_DEBUG=1 \
   omp
   ```

## Repository Layout

| Path | Description |
| --- | --- |
| `src/` | Rust binary (`agyrs-omp`): CLI, NDJSON IPC server, ACP client, loopback MCP bridge, permission/hook guard, multi-account failover, Nano Banana image runner, auto-updater |
| `plugin/index.js` | Zero-dependency ESM Oh-My-Pi extension |
| `plugin/index.test.js` | Node built-in test runner (`node:test`) suite for `plugin/index.js` |
| `install.sh`, `install.ps1` | macOS/Linux (Bash 3.2+) and Windows (PowerShell) installers |
| `.github/workflows/` | Cross-platform CI (`ci.yml`) and release packaging (`release.yml`) |

## Coding Guidelines

- **Pass all CI checks before opening a PR:**
  - `cargo clippy --all-targets -- -D warnings`
  - `cargo test`
  - `node --test plugin/index.test.js`
  - `bash -n install.sh` (if you modify `install.sh`; keep compatibility with macOS Bash 3.2)
- **Keep `plugin/index.js` dependency-free:** It is distributed directly as a standalone ESM file without `node_modules` and must work on Node `>= 18`.
- **Keep stdout clean in Rust:** Logs must go to `stderr` via `tracing`; `stdout` is strictly reserved for NDJSON IPC and JSON CLI output.
- **Think cross-platform:** CI builds and tests on Linux, macOS, and Windows. Check `#[cfg(unix)]` / `#[cfg(windows)]` branches for warnings or platform-specific file-locking behavior.
- **Write targeted tests:**
  - For Rust ACP/runtime behavior, implement a scripted `AcpBackend` fake (see `src/runtime.rs`) rather than calling a live `agy` binary.
  - For JS plugin tests, use temporary directories via `AGYRS_OMP_STATE_DIR` / `AGYRS_OMP_BIN` so tests never touch `~/.omp`.
- **No sensitive data:** Never commit real email addresses, local user paths, or OAuth tokens. Use placeholders such as `example@gmail.com` in tests and documentation.

## Commits & Pull Requests

- Use [Conventional Commits](https://www.conventionalcommits.org/) for commit messages (e.g., `fix(runtime): ...`, `feat(image): ...`, `docs: ...`, `perf: ...`).
- Keep PRs focused on a single fix or feature.
- In your PR description, briefly explain **why** the change is needed, note any user-facing or IPC changes, and list the checks you ran.

## Reporting Bugs & Security Issues

When opening a bug report, please include:
- OS and architecture
- Versions of `agyrs-omp`, `agy`, and `omp`
- Output of `agyrs-omp doctor` (with any personal emails or paths redacted)
- Relevant `AGYRS_OMP_LOG=debug` output (never include OAuth tokens or bearer secrets)

For security vulnerabilities (token handling, permission bypasses, MCP auth, updater integrity), avoid posting exploit details or credentials publicly — open a private security advisory on GitHub or contact the maintainer directly.

## Release Process (Maintainers)

1. Update the version in `Cargo.toml`, `Cargo.lock`, and `package.json`.
2. Add a `## [X.Y.Z] - YYYY-MM-DD` section at the top of `CHANGELOG.md` (`.github/workflows/release.yml` extracts this section automatically as the GitHub Release notes).
3. Run the full check suite (`cargo clippy --all-targets -- -D warnings && cargo test && node --test plugin/index.test.js`).
4. Commit (`release: vX.Y.Z`), create an annotated or lightweight tag `vX.Y.Z`, and push both `main` and the tag. GitHub Actions builds cross-platform binaries, generates `SHA256SUMS.txt`, and publishes the GitHub Release.
