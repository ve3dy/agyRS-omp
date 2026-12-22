# AGENTS.md

Guidance for coding agents working in `agyRS-omp`.

## Project Overview

`agyRS-omp` is a Google Antigravity ACP provider and Gemini Nano Banana image-generation plugin for Oh-My-Pi (`omp`). It has two tightly coupled halves:

1. **Rust binary (`agyrs-omp`, Edition 2024, `src/`)**
   - `serve`: long-lived NDJSON stdin/stdout sidecar driven by `plugin/index.js`.
   - `hook-guard`: ultra-fast synchronous `PreToolUse` hook invoked by `agy acp` (must stay low-latency).
   - Standalone CLI commands: `doctor`, `models`, `image`, `update`, `account`.
2. **OMP plugin (`plugin/index.js`, Node `>=18`, ESM, zero npm dependencies)**
   - Spawns `agyrs-omp serve`, registers the `antigravity-acp` provider + native usage provider, `antigravity_generate_image` tool, `/agyrs` slash command (with interactive pickers & tab completion), and inline terminal image rendering.

## Commands & Verification

Run the checks matching `.github/workflows/ci.yml` after code changes:

```bash
cargo clippy --all-targets -- -D warnings
cargo test
node --test plugin/index.test.js
bash -n install.sh          # whenever install.sh is modified
cargo build --release       # release binary at target/release/agyrs-omp
```

Debugging / local overrides:
- `AGYRS_OMP_BIN` — point `plugin/index.js` at a local binary (e.g. `./target/release/agyrs-omp`).
- `AGYRS_OMP_STATE_DIR` — isolate `config.json`, `models.json`, and `accounts/` from `~/.omp/agent/agyrs-omp`.
- `AGYRS_OMP_LOG=debug` — Rust `tracing` filter (writes to **stderr**).
- `AGYRS_OMP_DEBUG=1` — enables JS-side debug logging in `plugin/index.js`.

## Architecture & Module Map

- `src/main.rs` — Clap CLI entry. `Commands::HookGuard` exits synchronously **before** initializing Tokio or `tracing`.
- `src/ipc.rs` — NDJSON stdin/stdout protocol between `plugin/index.js` and `Runtime`.
- `src/runtime.rs` — `Runtime`, `ManagedSession`, turn execution, single-flight multi-account failover, model/effort sync, host permission brokering, usage reporting.
- `src/acp/`
  - `protocol.rs` — ACP JSON-RPC types and `SessionUpdateEvent` parser.
  - `rpc.rs` — `RpcConnection` over `agy acp --stdio` (stdin/stdout framing, broadcast notifications, stderr ring buffer, `kill_on_drop`).
  - `client.rs` — `AcpBackend` trait (primary test seam), `StdioAcpBackend`, `PromptStream` (aborts worker on drop), `discover_models`.
- `src/mcp/`
  - `server.rs` — Loopback Axum HTTP MCP server (`127.0.0.1:0`, `/mcp/{bridge_id}`) with constant-time Bearer auth.
  - `bridge.rs` — `SessionBridge` mapping OMP tools onto MCP server `omp`, zero-clone cached `tools/list`, RAII `CallLease` evicting timed-out/cancelled pending calls.
- `src/permissions.rs` — `PermissionPolicy` (`Bridged`, `NativeAcp`, `ImageRunner`) and `evaluate_hook_guard`.
- `src/sync.rs` — `ConversationSync` (structural message hashing, bounded `<omp_conversation_history>` replay), `UsageTracker` (non-overlapping per-step deltas), system prompt sanitization.
- `src/accounts.rs` — Multi-account profiles, ID validation/derivation, isolated environment setup, `agy` login/logout/status/usage probes, failover classification & cooldown tracking.
- `src/config.rs` — `PluginConfig`, model cache, effort resolution, atomic private file writes, isolated Gemini dir / token sync, resilient directory move & removal.
- `src/nano_banana.rs` — Dedicated `image-generator` subagent runner (`GuardProfile::ImageRunner`), abort support, path extraction, inline base64 preview packaging, account failover.
- `src/updater.rs` — GitHub Releases check (24h cache) and atomic self-update with SHA-256 verification.
- `plugin/index.js` / `plugin/index.test.js` — OMP extension and its `node:test` unit suite.
- `install.sh` / `install.ps1` — macOS/Linux and Windows installers.

## Critical Invariants & Gotchas

- **Stdout is wire-only in Rust.** Never print logs, warnings, or debug text to stdout (`serve`, `hook-guard`, and JSON CLI commands depend on clean stdout). All `tracing` output goes to stderr.
- **Keep `hook-guard` synchronous.** Do not move `Commands::HookGuard` behind Tokio or tracing initialization; it runs on every `agy acp` tool call.
- **Bridged MCP server names can be suffixed.** `agy acp` (v1.5.32+) may expose the bridged OMP MCP server as `omp_<hex>` or `omp-<id>`. Always check via `permissions::is_bridged_omp_server_name` rather than `server == "omp"`.
- **Full permissions without blocking guardrails.** `ToolMode::Bridged` (default `PermissionMode::Yolo`) bridges OMP tools over loopback MCP while keeping native Antigravity tools (such as `read_file` with `VideoOptions`/multimodal options) enabled with full permissions and no blocking `PreToolUse` `hooks.json` guard. `ensure_isolated_gemini_dir_for_account` removes any stale `hooks.json`, and `hook-guard` remains a synchronous allow-all compatibility shim for any stale hook files.
- **Only cache confirmed ACP model/effort.** In `src/runtime.rs`, only update `ManagedSession.current_model` / `current_effort` when `agy acp` confirms them in `configOptions`, and reset them on `session/set_config_option` failure or `plan model not specified` / `failed to construct executor` so sessions recover after offline starts.
- **Keep system prompt identity sanitization.** `src/sync.rs` rewrites `"omp's trusted coding assistant"` to `"the trusted coding assistant for omp"` because Google Cloud Code's consumer OAuth endpoint returns HTTP 429 `RESOURCE_EXHAUSTED` on the original phrase.
- **Windows multi-account isolation.** Do not override `APPDATA` or `LOCALAPPDATA` for isolated accounts on Windows (breaks Chrome OAuth login and causes `os error 5`); keep `USERPROFILE`, `HOME`, and `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`, and use `move_staged_account_dir` / `remove_dir_all_resilient` for locked directory handling.
- **Security invariants.**
  - Keep constant-time Bearer token verification in `src/mcp/server.rs`.
  - In `src/updater.rs`, keep `ALLOWED_DOWNLOAD_HOSTS`, SHA-256 verification, and separate `download_client` so `GITHUB_TOKEN`/`GH_TOKEN` are never sent to asset download URLs or redirects.
  - Validate account IDs (`validate_account_id`) and app-data dir names (`validate_app_data_dir_name`) against traversal and reserved names.
- **OMP usage provider refresh.** In `plugin/index.js`, keep `minRefreshIntervalMs` omitted on the registered usage provider so OMP `usage.invalidate()` / manual refreshes are not throttled.
- **Cross-platform CI.** CI runs Clippy (`-D warnings`) and tests on Ubuntu, macOS, and Windows. Watch `#[cfg(unix)]` / `#[cfg(windows)]` imports and dead code. Keep `install.sh` compatible with macOS Bash 3.2 (no `mapfile`, associative arrays, or `${var,,}`).
- **Zero-dependency JS plugin.** Do not add runtime npm dependencies to `plugin/index.js`; `package.json` ships `plugin/index.js` directly without `node_modules`.
- **Privacy in tests/docs.** Use placeholder addresses like `example@gmail.com` — never real emails, local paths, or tokens.

## Conventions

- **Unit testing:** Mock `AcpBackend` in Rust tests (see `src/runtime.rs` tests) instead of spawning live `agy` processes. In `plugin/index.test.js`, isolate state with temp directories and `AGYRS_OMP_STATE_DIR` / `AGYRS_OMP_BIN`.
- **IPC changes:** Keep `src/ipc.rs` commands/events and `plugin/index.js` handlers in lockstep.
- **Commits:** Conventional Commits (`feat(scope): ...`, `fix(scope): ...`, `perf: ...`, `docs: ...`, `release: vX.Y.Z`).
- **Releases:** Keep version numbers synchronized across `Cargo.toml`, `Cargo.lock`, `package.json`, and `CHANGELOG.md` (`## [X.Y.Z] - YYYY-MM-DD`, which `.github/workflows/release.yml` parses for GitHub Release notes).
