# Changelog

All notable changes to `agyRS-omp` are documented in this file.

## [0.1.1] - 2026-12-18

### What's New

#### Multi-Account Support & Automatic Failover
- **Isolated Google accounts:** Add extra Antigravity accounts via `/agyrs login` → `+ Add new account` (or `/agyrs login <name>`). Each account uses a private isolated home directory (`AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`) without overwriting your primary `default` login or OS keychain.
- **Automatic email-based naming & safe rollback:** New accounts are automatically named from the signed-in Google email (e.g. `example@gmail.com` → `example`). Cancelled or failed sign-ins roll back cleanly without leaving empty account slots behind.
- **Automatic failover:** When a turn hits quota limits, HTTP 429 / `RESOURCE_EXHAUSTED`, auth errors, or 503 overload, `agyrs-omp` puts the affected account into cooldown, switches to the next healthy enabled account, and completes the turn seamlessly. Manage accounts and failover with `/agyrs account <list|use|enable|disable|failover>`.

#### Native OMP `/usage` Dashboard Integration
- **Pooled 4-bar overview:** Antigravity quotas now appear directly inside OMP's `/usage` command as 4 concise bars (`Gemini 5h`, `Gemini 7d`, `Claude/GPT 5h`, `Claude/GPT 7d`) across all enabled accounts.
- **Per-account Details (`Enter` / `d`):** Press `Enter` or `d` inside `/usage` to see each account's individual remaining percentage and reset countdown.
- **Failover-aware & instant refresh:** Disabled accounts are excluded from pooled usage, turning auto-failover `off` switches `/usage` to show only the active account's quota, and toggling accounts or failover invalidates OMP's usage cache immediately.
- **Cleaner `/agyrs account usage`:** Consistent window labels (`Gemini 5h`, `Gemini 7d`, `Claude/GPT 5h`, `Claude/GPT 7d`), aligned percentages, and relative reset countdowns.

#### Interactive `/agyrs` Pickers & Tab Autocompletion
- **Subcommand & argument completion:** Typing `/agyrs ` in OMP now tab-completes subcommands, flags, and configured account names with clean single-space progression.
- **Native interactive pickers:** Running `/agyrs login`, `/agyrs logout`, `/agyrs account use|enable|disable|failover`, `/agyrs mode`, or `/agyrs image` without arguments opens OMP's native picker/input UI.

### Fixes
- **Bridged MCP server naming (`agy acp` v1.5.32):** Resolved a deadlock where `agy acp` exposed the bridged OMP MCP server under a session-suffixed name (`omp_<8hex>`). `hook-guard`, permission policy, and bridge directives now handle both `omp` and `omp_<id>` while still blocking native Antigravity tools and unrelated servers.
- **Reliable OAuth sign-in on isolated accounts:** Switched `oauth-personal` login to direct `agy login` (avoiding ACP's blank embedded `/onboarding` page) and linked isolated `<gemini_dir>/<app_data_dir>` to `../home/.gemini/<app_data_dir>` so `agy acp` reads tokens written by `agy login`.
- **Conversation history truncation:** Bounded `<omp_conversation_history>` on fresh/rebuilt ACP sessions by capping large tool outputs and dropping oldest turns first so recent turns and the latest user prompt are never clipped.

## [0.1.0] - 2026-12-17

### Added
- Google Antigravity ACP provider for Oh-My-Pi (`omp`) written in Rust (`agy acp --stdio`).
- Authenticated loopback HTTP MCP bridge executing all OMP tools (`read`, `edit`, `write`, `bash`, `grep`, `find`, `glob`, `lsp`, `ast_edit`, `task`, `todo`, `web_search`, extension & MCP tools) inside Antigravity turns.
- Isolated `--gemini-dir` (`--include-default-customizations=false`) with fast synchronous `agyrs-omp hook-guard` `PreToolUse` hook enforcing 100% OMP tool exclusivity (blocking native Antigravity tools including read-only `read_file`).
- Default `--dangerously-skip-permissions` and `yolo` permission mode for `agy acp` (zero permission prompt stalls while OMP owns tool approval).
- Native OMP metrics: exact non-overlapping per-step token & cache deltas, `reasoningTokens`, `ttft`, `duration`, `responseId`, `promptCache`, and thinking-block durations (powering OMP's `tok/s` speed counter and context usage bar).
- Deep background ACP warmup on `session_start`, JS→Rust IPC delta caching for tools/systemPrompt, zero-clone `tools/list` caching, and 20 ms default tool-batch coalescing.
- Gemini Nano Banana image generation via `antigravity_generate_image` tool and `/agyrs image` with abort support and inline previews.
- Built-in auto-updater (`agyrs-omp update` / `/agyrs update`) with 24-hour background checks and SHA-256 verification.
- One-command installers (`install.sh` for macOS/Linux, `install.ps1` for Windows) and cross-platform GitHub Release workflows.
