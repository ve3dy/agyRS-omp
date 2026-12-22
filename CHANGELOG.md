# Changelog

All notable changes to `agyRS-omp` are documented in this file.

## [0.2.6] - 2026-12-22

### What's New
- **Full native Antigravity tool permissions in `bridged` mode (no blocking guardrails):** Removed the `PreToolUse` `hooks.json` native-tool block so `bridged` mode keeps all OMP tools bridged over loopback MCP while also allowing built-in Antigravity tools with full permissions (`permission_mode` defaults to `yolo` with `--dangerously-skip-permissions`, or honors `auto-edit` / `default` when explicitly set). Native `read_file` multimodal inspection (`VideoOptions`, `AudioOptions`, `DocumentOptions`, `SpreadsheetOptions`, `ImageOptions`) and reading offloaded MCP step outputs (`.system_generated/steps/*/media_*.webp`, `output.txt`) now work directly inside `bridged` mode without switching to `native-acp`.
- **Automatic cleanup of stale `hooks.json` & faster tool execution:** Isolated `--gemini-dir` setup now removes any stale `config/hooks.json` written by earlier versions across `bridged`, `native-acp`, and `image` profiles (eliminating per-tool-call hook subprocess spawns), while keeping `agyrs-omp hook-guard` as a synchronous allow-all compatibility shim.
- **Unrestricted Nano Banana `ImageRunner` permissions & prompt updates:** Granted full permissions to `ImageRunner` (with `--dangerously-skip-permissions` when enabled) while preserving reference-image filtering on returned paths; updated `[OMP Host Tool Bridge Directives]` and `/agyrs mode` descriptions to reflect bridged OMP + native Antigravity tool availability, and restarted ACP on `permission_mode` changes in `bridged` mode as well.

## [0.2.5] - 2026-12-21

### Fixes
- **Source-checkout `/agyrs update` in GUI/minimal-`PATH` environments:** Resolved `cargo` (`$CARGO`, `PATH`, `$CARGO_HOME/bin`, `~/.cargo/bin`, and standard Unix system/Homebrew directories) and `git` explicitly and augmented child `PATH` before running `git pull --ff-only` and `cargo build --release`, fixing `failed to run cargo build --release: No such file or directory (os error 2)` when OMP is launched from GUI apps without `~/.cargo/bin` in `PATH`.
- **Checkout update hardening (Windows, dirty-tree checks & cache sync):** Required `<repo>/target/(release|debug)/` layout in git checkout detection so standalone `bin/` installs never misdetect an ancestor repo; checked `git status --porcelain --untracked-files=no` exit status so untracked scratch files don't block updates while modified tracked files still abort cleanly; moved running Windows `target\release\agyrs-omp.exe` aside before `cargo build --release` (with rollback on build failure) to avoid `os error 5` file-lock errors; recorded the built `Cargo.toml` version into `update-check.json` (`installedVersion`) so `/agyrs doctor` and follow-up `/agyrs update` calls reflect the installed build immediately.

## [0.2.4] - 2026-12-21

### Fixes
- **Transparent recovery from unexpected `agy acp` exits (`-32099`) & backend replacements (`-32000`):** Unified turn failure recovery across `session/new`, `session/set_config_option`, and `session/prompt` (plus Nano Banana image generation) so concurrent turns (main, advisor, and subagents) automatically respawn a single shared `agy acp` backend and retry transparently when the process exits or is replaced before visible output—while preserving bounded retry caps, quota/auth failover priority, and dead-backend cleanup after mid-stream crashes.
- **Eliminated shutdown `-32099` races & post-close RPC hangs:** `RpcConnection::shutdown()` now marks the connection dead, aborts I/O tasks, and drains pending RPCs with `-32000: ACP connection shut down` *before* killing the child process; atomic `PendingState` prevents requests arriving after EOF/shutdown from hanging on `rx.await`, and `is_alive()` checks atomic liveness immediately on stdout EOF or stdin EPIPE.
- **Faster, lock-free account failover & manual switching:** Added monotonic backend generation tracking (`backend_gen`) across `AccountPool` and `ManagedSession` so failover and manual switches unregister only stale-generation MCP bridges immediately without blocking on sibling `ManagedSession` mutexes, waiting on sequential `session/close` RPCs before `SIGKILL`, stalling up to 2s on `child.wait()`, or tearing down brand-new sessions on the replacement backend.
- **Sibling-safe stall/cancel isolation & auth failover coverage:** Scoped first idle-stall and wedged-cancel teardowns to the affected session when healthy concurrent turns are active on the shared backend (escalating to a shared reset only when solo, dead, or stalled again on retry), and classified `"error getting token source"` as `AuthFailure`.

## [0.2.3] - 2026-12-21

### Fixes
- **`default` account OAuth token & live account-switch synchronization:** Mirrored `default` account OAuth tokens and keyring-fallback markers from `<home>/.gemini/<app_data_dir>` into isolated `agy-gemini-{bridged,native,image}` profiles (mirroring deletions so stale tokens or keyring-unavailable markers never stick `agy acp` to a previous account while `agy usage` shows the new one), purged stale copies on logout, forced a fresh ACP backend on explicit manual account switches (including re-selecting the active account after external `agy login`), detected external `config.json` changes live across sidecar operations, and cleared stale `AuthFailure` cooldowns once live auth/usage/doctor probes confirm sign-in.
- **Post-update hook-guard & source-checkout updater hardening:** Normalized `current_exe()` across Linux (`(deleted)`), macOS (`.agyrs-omp-backup-*`), and Windows (`agyrs-omp.exe.old-*`) so `hooks.json` and subsequent self-updates always target the live `agyrs-omp` binary even before restarting OMP; prioritized `git pull && cargo build --release` over release-archive extraction when running `/agyrs update` inside a git source checkout.
- **Nano Banana image-editing accuracy & Windows path handling:** Excluded input `reference_images` from generated-path extraction so image-edit calls never copy an unmodified input file to `output_path` or suppress inline-quota failover when the model mentions the reference path; extracted unescaped JSON string leaves and normalized `file:///C:/...` URIs for Windows; made `session/new` cancellable and skipped redundant `session/close` delays after aborts.
- **Multi-account concurrency, MCP bridge & CLI/plugin polish:** Reloaded disk `config.json` before `add`/`login`/`logout` account mutations so concurrent CLI or multi-window account additions cannot overwrite existing isolated directories; kept `AGYRS_OMP_AGY_BIN` active across disk reloads; failed orphaned emitted MCP tool calls on partial resumption batches instead of waiting until timeout; retried transparently when a concurrent backend reset replaces the active backend during `session/new`; aborted `RpcConnection` background tasks on drop; fixed `/agyrs doctor` to display `report.error` when `ok: false` instead of printing `agyrs-omp OK`; surfaced `/agyrs logout` warnings; rejected directory paths in `AGYRS_OMP_BIN`; and hid standby quota bars in `/usage` when auto-failover is off and the active account failed.

## [0.2.2] - 2026-12-20

### Fixes
- **False-positive HTTP 429 stalls on OMP v19.8.4 `hashline` edit mode ([#1](https://github.com/ve3dy/agyRS-omp/issues/1)):** Generalized `sanitize_system_prompt_for_agy` to a single-pass multi-phrase table and added a meaning-preserving rewrite for OMP v19.8.4's `hashline` edit instruction clause (`Touch displayed changed lines only; …`) that triggered silent `RESOURCE_EXHAUSTED` retry backoff on Google Cloud Code's consumer OAuth endpoint.
- **Windows self-update resilience & race protection:** Switched Windows executable swaps in `src/updater.rs` from a fixed `agyrs-omp.exe.old` filename to unique `<exe>.old-<token>` side-by-side backups (matching `install.ps1`) with opportunistic cleanup of stale unlocked backups, switched staged plugin/binary swaps to retry-backed filesystem helpers (`rename_with_retry` / `remove_dir_all_resilient`), guarded `perform_update` with `UpdateFileLock` so manual `/agyrs update` cannot race startup background auto-update, and short-circuited redundant re-downloads when the latest version is already installed awaiting an OMP restart (also reflected in `/agyrs doctor` and `/agyrs update --check`).

## [0.2.1] - 2026-12-20

### Fixes
- **Automatic failover on inline `agy acp` quota & API errors:** `agy acp` delivers `CortexStepErrorMessage` steps (such as `Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h29m44s.`) as `agent_message_chunk` (`"\n⚠ <error>\n"`) followed by `stopReason: "end_turn"` rather than a JSON-RPC error. `turn_loop` and `nano_banana` now detect and buffer candidate inline error steps before flushing to OMP, failing over seamlessly on the same turn (while guarding against false positives when real model tokens are generated), expanding quota/high-traffic classification (`quota reached`, `quota_exhausted`, `exhausted your capacity`, `experiencing high traffic`), parsing `"Resets in 3h29m44s"` / `"reset after"` / `"a minute"` compound cooldown hints, emitting retrying turn progress, and reloading persisted `config.json` on failover so externally added accounts are discovered without restarting OMP.

### What's New
- **OMP-style immediate startup auto-updater (no 24-hour wait):** Replaced the 24-hour update-check TTL with ETag (`If-None-Match`) conditional GitHub Releases checks (zero rate-limit cost on `304 Not Modified`, 60s burst dedup) and non-blocking background auto-install on startup for installed binaries (`auto_update: true`, skipped in git source checkouts, guarded by `.update.lock`, configurable via `AGYRS_OMP_AUTO_UPDATE` / `AGYRS_OMP_NO_AUTO_UPDATE`), delivering `update_status` notifications once the main UI attaches.

## [0.2.0] - 2026-12-19

### Upgrading from v0.1.x
> `v0.2.0` splits `plugin/index.js` into 10 ESM modules and switches GitHub Releases from loose binaries to self-contained platform archives (`.tar.gz` / `.zip`). Older `v0.1.x` installations cannot self-update across this format change via `/agyrs update` — re-run the installer once, then restart any open `omp` sessions. From `v0.2.0` onward, `/agyrs update` and `agyrs-omp update` work normally again.
>
> - **macOS & Linux:** `curl -fsSL https://raw.githubusercontent.com/ve3dy/agyRS-omp/main/install.sh | bash`
> - **Windows (PowerShell):** `irm https://raw.githubusercontent.com/ve3dy/agyRS-omp/main/install.ps1 | iex`

### What's New
- **Idle-stall watchdog & safe auto-retry:** Added a configurable `idleStallTimeoutSecs` watchdog that detects silent upstream hangs during ACP turns and retries once automatically when no visible text has been emitted yet, alongside live `turn_progress` updates (`tool_call`, `retrying`), cancellable `session/new` and `session/set_config_option` RPCs, and automatic wedged-backend resets.
- **Smooth streaming & calmer activity indicators:** Added a 16ms `LiveStreamPacer` for surrogate-pair-safe text and thinking streaming, accurate thinking duration tracking, unwrapped bridged OMP tool names in the working line (`Preparing bash…` instead of `Preparing call_mcp_tool…`), and human-readable elapsed durations (`m`/`h`).
- **Unified Nano Banana multi-account failover:** `antigravity_generate_image` and `/agyrs image` now share `AccountPool`'s `AccountHealthTracker` for consistent failover, cooldown tracking, and account recovery alongside chat turns.
- **Self-contained platform release archives & atomic updater:** GitHub Releases now ship 5 platform archives (`agyrs-omp-{darwin,linux}-{arm64,x64}.tar.gz` and `agyrs-omp-windows-x64.zip`, each containing `bin/`, `package.json`, and `plugin/*.js` validated against `package.json`'s `files` list) plus `SHA256SUMS.txt`. `agyrs-omp update` (`/agyrs update`), `install.sh`, and `install.ps1` verify the archive SHA-256, validate entries fail-closed before extraction, atomically swap `plugin/`, `package.json`, and the binary with rollback on failure, and remove obsolete plugin modules.

### Performance
- **Warm ACP session preservation across OMP pruning:** `ConversationSync` now tolerates non-destructive OMP in-place mutations (provider image-limit omissions, Spotlight `toolResult` trimming, and assistant thinking stripping) without discarding warm ACP sessions, while still resetting on true divergence (prompt edits, rewinds, replaced images, branches, compactions, or tool identity changes) and logging rebuild reasons.
- **Lower per-turn overhead:** Cached `Arc`-backed tool definitions, system prompts, and precomputed hashes across turns; eliminated double `OutboundEvent` serialization in `src/ipc.rs`; made JS `buildToolsSignature` order-independent with `WeakMap` per-tool schema caching; bounded concurrent multi-account probing (`Semaphore(4)`); and reduced cloning/allocations in ACP RPC/protocol parsing, effort lookup, and message matching.

### Fixes
- **Concurrency, failover & session cache reliability:** Offloaded `ConfigFileLock` disk I/O and isolated account filesystem moves/purges to `tokio::task::spawn_blocking` without holding in-memory config write locks; made `failover_to_next_account` atomic under a single health lock; deferred clearing account health until login, verification, and persistence succeed; prevented `session_delta_cache` misses from poisoning cached state; fixed orphaned session cleanup in `reset_acp_backend_if_same`; and logged IPC serialization failures with fallback reply error envelopes.
- **JS plugin stability & CLI polish:** Fixed `RustBridgeClient.shutdown()` to reject in-flight requests and notify active turn listeners instead of hanging; prevented subagent `/agyrs` invocations from overwriting main `latestCtx`; unified `start_turn` RPC rejection error framing; fixed `buildToolsSignature` edge cases (omitted `parameters`, `undefined` array entries, circular references); reconciled `/agyrs account add --no-login` auto-naming with `/agyrs login add --no-login`; and rejected unknown flags in `/agyrs account usage`.

### Architecture
- **Acyclic modular Rust & zero-dependency ESM layout:** Decomposed the Rust runtime, config, and sync layers into focused acyclic modules (`types`, `account_fs`, `account_pool`, `account_ops`, `account_probe`, `session_driver`, `turn_loop`, `prompt_format`, `fs_util`, `models`) and split `plugin/index.js` into 10 zero-dependency ESM modules (`activity`, `bridge`, `commands`, `commands-account`, `commands-completions`, `images`, `index`, `lifecycle`, `stream`, `usage`) backed by 101 Rust tests and 38 JS tests.

## [0.1.10] - 2026-12-19

### Fixes
- **Cleaner single-line ACP turn activity indicator:** Replaced the duplicate above-editor widget and `"Waiting for Antigravity ACP"` wording with OMP's native single working line (`Thinking…`, `Preparing tool call…`, and `Still working (Xs) — Esc to cancel`), delayed initial TTFT overrides to 12s, and deferred elapsed-second counters until 15s of silence.

## [0.1.9] - 2026-12-19

### Fixes
- **Live ACP turn activity indicator during silent tool-call buffering:** Added a foreground-only pulsing activity widget (`agyrs-acp-turn-activity`) and working-message update in `plugin/index.js` when `agy acp` is silent for more than 4 seconds while waiting for the model or buffering large tool-call payloads (escalating to a warning with `Esc to cancel` after 90 seconds), clearing immediately on the next delta, tool call, completion, abort, or session switch. Subagent turns never touch the interactive UI.
- **Accurate token generation & `tok/s` speed on tool-call turns:** Stopped emitting synthetic single-burst `toolcall_delta` payloads when `agy acp` delivers completed buffered tool calls, and preserved accurate `ttft` on buffered tool-only turns instead of stamping `ttft` at tool-call completion.

## [0.1.8] - 2026-12-19

### Fixes
- **Spurious mid-turn `Aborted` caused by parked subagent disposal:** OMP reuses a single loaded extension instance (`preloadedExtensions`) across the main session and all spawned subagents/advisors. Previously, when OMP retired an idle subagent and emitted `session_shutdown`, `plugin/index.js` closed every tracked session and shut down the shared `agyrs-omp` sidecar, abruptly aborting active turns on the main session and sibling subagents. Subagent `session_shutdown`, `session_compact`, and `session_switch` events now close only that subagent's own ACP session without touching the shared sidecar or other active sessions, and subagent `session_start`/`agent_start` events no longer overwrite interactive UI context or trigger redundant warmups.
- **Non-blocking ACP session teardown:** Released the `Runtime::acp` mutex before awaiting `session/close` in `Runtime::close_session` so retiring subagent sessions never block concurrent turns.

## [0.1.7] - 2026-12-19

### Fixes
- **ACP prompt cancellation race (`-32603: the running prompt is being cancelled`):** Park cancelled ACP prompt streams and wait for cancellation to settle before issuing the next `session/prompt`, defer MCP `toolResult` resolution until `!has_user_steering` so mid-tool-batch rule injections or steering interrupts do not unblock a doomed turn before cancelling it, and retry transparently with cancellable backoff if `agy acp` still reports an active cancellation before emitting content.
- **Gemini Helium offline fallback:** Added `gemini-helium` (`Gemini Helium`) to offline fallback model catalogs in `src/config.rs` and `plugin/index.js` and aligned fallback display names with live Antigravity ACP.

## [0.1.6] - 2026-12-18

### Fixes
- **ACP model state recovery after offline/failed config sync:** Only cache `current_model` and `current_effort` on a session when Antigravity ACP confirms them in `configOptions`, so sessions started while offline automatically re-apply the model on the next turn once connectivity returns instead of staying stuck on `plan model not specified`.
- **Clearer model-selection diagnostics:** Reset cached model/effort on `plan model not specified` / `failed to construct executor` or `session/set_config_option` failures, and include the underlying `set_config_option` error or an offline/model-catalog hint in the surfaced error message.

## [0.1.5] - 2026-12-18

### Fixes
- **Windows multi-account OAuth login (`Access is denied (os error 5)` & blank Chrome profile):** Stopped overriding `APPDATA` and `LOCALAPPDATA` for isolated accounts on Windows (keeping `USERPROFILE`, `HOME`, and `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` isolated for `agy`). Browsers spawned by `agy login` (Chrome, Edge, Brave, Firefox) now open directly in the user's existing signed-in browser profile instead of creating a blank profile inside `.pending-*` and holding directory locks—no Administrator privileges required.
- **Resilient staging directory promotion & Windows file locks:** Added retry-with-backoff and a safe copy fallback (`move_staged_account_dir`) when promoting `.pending-*` account directories if antivirus, indexing, or background processes briefly hold a handle, plus read-only-safe resilient removal (`remove_dir_all_resilient`) and `cleanupWarning` handling when removing accounts.

## [0.1.4] - 2026-12-18

### What's New
- **Pulsing image generation indicator:** `/agyrs image` now shows a live pulsing indicator above the OMP composer (`○ ◎ ◉ ● ◉ ◎`) with the prompt preview and elapsed timer while Nano Banana generates, clearing cleanly on completion or error. `antigravity_generate_image` tool calls also display the pulsing status during execution.
- **Inline picture previews in OMP:** Generated images from both `/agyrs image` and `antigravity_generate_image` now render directly inline inside OMP via `@oh-my-pi/pi-tui` `<image>` nodes and native blobs (Kitty / iTerm2 / Sixel / Tern) alongside the saved file path, with pure-JS PNG/JPEG/GIF/WebP dimension detection and clean text fallback on non-graphics terminals. `/agyrs image` results are excluded from LLM context (`excludeFromContext: true`).

## [0.1.3] - 2026-12-18

### Fixes
- **Nano Banana image runner (`hook-guard` & ACP policy):** Allowed internal `generate_image` and `send_message` tools invoked by Antigravity's `image-generator` subagent in `ImageRunner` mode while keeping `read_file` path-gated and all other built-in tools blocked. Fixed Nano Banana startup cancellation, preserved per-account failover errors, logged config-option warnings, and registered/unregistered IPC `generate_image` turns synchronously to prevent cancel races and `active_turns` leaks.
- **Multi-account switching, failover & lifecycle:** Persisted auto-failover switches atomically via locked `update_on_disk`, excluded `AuthFailure` accounts from all-in-cooldown fallback, tightened 429 boundary and duration parsing, avoided spawning fresh ACP subprocesses solely for logout, made `doctor` degrade gracefully with stale-metadata cleanup, persisted `tier_name` during warmup, and avoided advancing conversation sync state on failed turns.
- **ACP RPC, MCP bridge, sync & updater:** Hardened ACP stdout/stderr readers against non-UTF-8 output (`read_until` + lossy UTF-8), added RAII cleanup for dropped/timed-out pending RPC requests, drained pending callers on shutdown, unified isolated `app_data_dir` resolution, raised loopback MCP server body limit to 32 MiB with `tools.listChanged: false`, preserved history sync framing for structured/image blocks, and fixed prerelease/build-metadata semver comparison in the updater.
- **OMP plugin shim:** Hashed the full system prompt signature, validated `schemaVersion === 1` on cached models, surfaced explicit errors for invalid `AGYRS_OMP_BIN`, honored already-expired `options.deadline`, fixed `/agyrs login` and `/agyrs account add` flag/positional parsing, improved tab completions (disabled-account filtering, `logout --keep`), surfaced `logoutWarning` notifications, validated `failover` args, and unified post-auth/pool refresh handling.

## [0.1.2] - 2026-12-18

### Security
- **Windows / multi-profile logout token cleanup:** `sync_isolated_token_files` now mirrors token deletions from `home` into copied profile directories on Windows, and logout/removal explicitly purges OAuth token files across `home` and all `agy-gemini-{bridged,native,image}` directories so logged-out accounts can never remain authenticated or resurrect.
- **Owner-only permissions & path validation:** State, account, XDG (`HOME`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME`, `XDG_RUNTIME_DIR`), and isolated `--gemini-dir` directories are created atomically with `0700` permissions (propagating `chmod` errors), sensitive files (`config.json`, `models-cache.json`, `update-check.json`, `hooks.json`, copied tokens) are written atomically with `0600`, `app_data_dir` is validated against path traversal, and Windows reserved device names are rejected in account IDs.
- **Account lifecycle concurrency & removal safety:** Serialized account mutations (`add`, `switch`, `remove`, `enable/disable`, `login`, `logout`, `try_failover`) to eliminate TOCTOU account confusion; prevented duplicate `add_account` races from overwriting existing account directories; added advisory file-locked reload-merge config saves; shut down active ACP backends and purged/removed isolated directories before finalizing removal; and surfaced remote sign-out warnings in `/agyrs logout`.
- **Updater token scoping & download allowlist:** Scoped ambient `GITHUB_TOKEN`/`GH_TOKEN` (`set_sensitive(true)`) strictly to `api.github.com` metadata requests, removed auth headers from public asset downloads, and enforced HTTPS + GitHub host allowlisting on release asset download URLs.
- **MCP auth, stderr secret redaction & permission guards:** Verified loopback MCP bearer tokens (with `black_box` constant-time comparison) before JSON body parsing; redacted `Bearer`, `ya29.*`, `1//*`, and `AIza*` tokens from captured `agy acp` stderr; unregistered orphaned session bridges if turns abort/switch during `session/new`; and stopped passing `--dangerously-skip-permissions` to `ImageRunner` or unisolated `Bridged` mode.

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
