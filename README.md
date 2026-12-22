<h1 align="center">
  <img src="assets/readme-banner.png" alt="agyRS-omp: Antigravity ACP for Oh-My-Pi, built in Rust" width="100%">
</h1>

<p align="center">
  <a href="#install"><b>Install</b></a>
  &nbsp;·&nbsp;
  <a href="#features">Features</a>
  &nbsp;·&nbsp;
  <a href="#usage">Usage</a>
  &nbsp;·&nbsp;
  <a href="#commands">Commands</a>
  &nbsp;·&nbsp;
  <a href="#modes">Modes</a>
  &nbsp;·&nbsp;
  <a href="#configuration">Configuration</a>
  &nbsp;·&nbsp;
  <a href="#development">Development</a>
</p>

<p align="center">
  Run Google Antigravity models inside <a href="https://github.com/can1357/oh-my-pi">Oh-My-Pi</a> with bridged OMP tools, full native Antigravity tool permissions, and Nano Banana image generation.
  <br>
  Mirrors: <a href="https://github.com/ve3dy/agyRS-omp">GitHub</a> · <a href="https://gitlab.com/ve3dy/agyRS-omp">GitLab</a>
</p>

## Features

- **Bridged OMP + full native Antigravity tools:** Bridges every OMP tool (`read`, `edit`, `write`, `bash`, `grep`, `find`, `glob`, `lsp`, `ast_edit`, `task`, `todo`, `web_search`, extensions, and MCP tools) over an authenticated loopback HTTP MCP server without blocking built-in Antigravity tools (such as native `read_file` with `VideoOptions`, `AudioOptions`, `DocumentOptions`, `SpreadsheetOptions`, and `ImageOptions`).
- **Fast boot, warm sessions & smooth streaming:** Isolates `agy acp` in a dedicated `--gemini-dir` with `--include-default-customizations=false`, warms up on `session_start`, caches unchanged tool schemas, preserves warm ACP sessions across OMP pruning, and paces text/thinking output smoothly.
- **Idle-stall watchdog & live progress:** Detects silent upstream hangs (`idleStallTimeoutSecs`), safely auto-retries once before visible text is emitted, and shows unwrapped tool names (`Preparing bash…`) on OMP's working line.
- **No permission stalls:** Passes `--dangerously-skip-permissions` to `agy acp` by default so OMP stays in charge of tool approvals.
- **Multi-account pooling & failover:** Add isolated Google accounts via `/agyrs login` (automatically named from Gmail), fail over seamlessly on quota/429/auth/503 errors, and inspect live pooled or active-only quotas directly inside OMP's native `/usage` dashboard.
- **Interactive `/agyrs` UX & autocompletion:** Tab-completes subcommands, flags, and account names in OMP, and opens native interactive pickers when arguments are omitted.
- **Nano Banana image generation:** Exposes `antigravity_generate_image` and `/agyrs image` to every model in OMP with inline terminal previews (Kitty / iTerm2 / Sixel / Tern), a pulsing progress indicator, and shared multi-account failover.
- **Built-in atomic updater:** Checks GitHub Releases every 24 hours and swaps self-contained platform archives (`.tar.gz` / `.zip`) atomically with SHA-256 verification and automatic rollback via `/agyrs update` or `agyrs-omp update`.

## Install

Requires Node.js 18+, Oh-My-Pi (`omp`), and Google Antigravity CLI (`agy` logged in). Tested with `agy` 1.5.32 and `omp` 19.7.1.

### macOS &amp; Linux

```bash
curl -fsSL https://raw.githubusercontent.com/ve3dy/agyRS-omp/main/install.sh | bash
```

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/ve3dy/agyRS-omp/main/install.ps1 | iex
```

The installer downloads the SHA-256 verified platform archive (`darwin-arm64`, `darwin-x64`, `linux-x64`, `linux-arm64`, `windows-x64`) containing the binary, `plugin/*.js` modules, and `package.json`, links the plugin with `omp plugin link`, and caches available models.

> **Upgrading from `v0.1.x`:** `v0.2.0` switched releases from loose binaries to self-contained platform archives. Re-run the installer above once (and restart any open `omp` sessions); from `v0.2.0` onward, `/agyrs update` works in place again.

To uninstall:

```bash
# macOS & Linux
curl -fsSL https://raw.githubusercontent.com/ve3dy/agyRS-omp/main/install.sh | bash -s -- --uninstall
```

```powershell
# Windows (PowerShell)
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/ve3dy/agyRS-omp/main/install.ps1))) -Uninstall
```

<details>
<summary>Build from source (requires Rust 1.85+)</summary>

```bash
git clone https://github.com/ve3dy/agyRS-omp.git
cd agyRS-omp
cargo build --release
omp plugin link .
./target/release/agyrs-omp doctor
```

</details>

## Usage

```bash
omp --model antigravity-acp/gemini-4-neon
```

Or run directly without linking:

```bash
omp -e ./plugin/index.js --model antigravity-acp/gemini-4-neon
```

Models and thinking effort levels are discovered live from `agy acp` and cached automatically. Run `/agyrs models` any time to refresh after an Antigravity CLI update.

### Image generation

`antigravity_generate_image` works from any OMP model and accepts `prompt` (required), `output_path`, `reference_images`, `aspect_ratio`, and `style`. It invokes Antigravity's `image-generator` subagent (Nano Banana) in an isolated runner and returns saved file paths plus inline previews up to 4 MiB.

## Commands

### Inside OMP

| Command | Description |
| --- | --- |
| `/agyrs doctor` (or `/agyrs status`) | Show ACP health, active account, failover state, tier, discovered models, modes, and sessions |
| `/agyrs login [name\|method] [--no-login]` | Open interactive picker to add a new account or re-authenticate an existing one (or pass a new/existing `<name>` directly) |
| `/agyrs logout [name] [--keep]` | Open interactive picker (or pass `<name>`) to sign out and remove an isolated account (`--keep` signs out only; `default` signs out only) |
| `/agyrs account list [--usage]` | List all configured Antigravity accounts with live sign-in status, cooldowns, and optional quota |
| `/agyrs account use [name]` | Open account picker (or pass `<name>`) to switch the active Antigravity account live |
| `/agyrs account enable\|disable [name]` | Open picker (or pass `<name>`) to include or exclude an account from switching, failover, and pooled `/usage` |
| `/agyrs account usage [name]` | Query live `agy usage` quota remaining across one or all accounts |
| `/agyrs account failover [on\|off] [cooldown_secs]` | Open picker (or pass args) to configure automatic failover and cooldown duration (default `300s`) |
| `/agyrs models` | Refresh models and effort levels from `agy acp` |
| `/agyrs mode [bridged\|native-acp] [yolo\|auto-edit\|default]` | Open mode picker (or pass args) to switch tool execution and permission mode |
| `/agyrs image [prompt]` | Open prompt input (or pass `<prompt>`) to generate an image with Nano Banana |
| `/agyrs update [--check\|--force]` | Check for or install the latest GitHub Release |

### CLI

```bash
agyrs-omp doctor
agyrs-omp account list [--usage]
agyrs-omp account add <name> [--login] [--no-browser]
agyrs-omp account use <name>
agyrs-omp account login [name] [--no-browser]
agyrs-omp account logout [name]
agyrs-omp account remove <name>
agyrs-omp account enable <name> | disable <name>
agyrs-omp account usage [name]
agyrs-omp account failover --enabled <true|false> [--cooldown <secs>]
agyrs-omp models [--cwd <path>] [--omp-format]
agyrs-omp image "<prompt>" [-o out.png] [--ref img.png] [--aspect-ratio 16:9] [--style "..."]
agyrs-omp update [--check] [--force]
```

## Multi-Account & Auto-Failover

- **`default` account**: Uses your normal Antigravity login (`agy login` / OS keychain) with zero migration needed.
- **Additional accounts** (e.g. `/agyrs login` → `+ Add new account`, `/agyrs login work`, or `agyrs-omp account add work --login`): When no name is provided, the account is automatically named from the signed-in Google email (e.g. `example@gmail.com` → `example`), with atomic rollback if sign-in is cancelled or fails. Each account gets a private (`0700`) isolated home directory and `--gemini-dir` under `~/.omp/agent/agyrs-omp/accounts/<name>/` with `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` (no Administrator privileges required on Windows), so `agy` stores separate per-account OAuth tokens on disk without touching or overwriting your OS keychain / primary login. Use `/agyrs logout` (or `/agyrs logout work`) to sign out and remove an isolated account.
- **Native OMP `/usage` dashboard**: Quotas appear directly inside OMP's `/usage` command. When auto-failover is `on`, enabled accounts are pooled into 4 concise overview bars (`Gemini 5h`, `Gemini 7d`, `Claude/GPT 5h`, `Claude/GPT 7d`) with per-account breakdowns in Details (`Enter` / `d`); disabled accounts are excluded, and turning auto-failover `off` switches `/usage` to show only the active account's quota.
- **Automatic failover** *(enabled by default)*: When a turn fails before streaming content due to quota exhaustion, HTTP 429 / `RESOURCE_EXHAUSTED`, auth errors (`Authentication required` / 401 / 403), or 503 overload, `agyrs-omp` puts the failed account into cooldown (respecting any retry-after hint or `failover_cooldown_secs`), switches to the next healthy enabled account, replays conversation history seamlessly, and completes the turn. Mid-stream failures arm the next account for subsequent turns without duplicating partial output. Nano Banana image generation (`antigravity_generate_image` / `/agyrs image`) shares the same failover and cooldown tracker.

## Modes

- **`bridged`** *(default)*: Bridges all OMP tools over loopback MCP while keeping built-in Antigravity tools enabled with full permissions (`permission_mode` defaults to `yolo` with `--dangerously-skip-permissions`, or can be set to `auto-edit` / `default`). Runs `agy acp` with `--include-default-customizations=false` and a clean isolated `--gemini-dir` (no blocking `PreToolUse` guardrails).
- **`native-acp`**: Antigravity executes its own built-in tools. `permission_mode` can be `yolo` *(default)*, `auto-edit`, or `default`.

## Configuration

State lives in `~/.omp/agent/agyrs-omp/` (`config.json`, `models-cache.json`, `update-check.json`, and isolated `agy-gemini-*` directories). Override with `AGYRS_OMP_STATE_DIR`.

| Key | Default | Notes |
| --- | --- | --- |
| `agy_bin` | auto | Path to `agy` binary |
| `app_data_dir` | `"antigravity-cli"` | Passed as `--app_data_dir` to `agy acp` |
| `active_account` | `"default"` | Currently active Antigravity account profile |
| `accounts` | `[{"id":"default",...}]` | Configured account profiles (isolated named accounts stored under `accounts/<id>/`) |
| `auto_failover` | `true` | Automatically fail over to the next healthy account on quota/rate-limit/auth errors |
| `failover_cooldown_secs` | `300` | Default cooldown seconds before retrying a rate-limited account (15 to 3600 s) |
| `tool_mode` | `"bridged"` | `"bridged"` or `"native-acp"` |
| `permission_mode` | `"yolo"` | `"yolo"`, `"auto-edit"`, or `"default"` |
| `dangerously_skip_permissions` | `true` | Pass `--dangerously-skip-permissions` to `agy acp` when `permission_mode` is `"yolo"` (and for Nano Banana image runs) |
| `batch_coalesce_ms` | `20` | Parallel tool-call batching window (5 to 500 ms) |
| `tool_call_timeout_secs` | `600` | Bridged tool timeout (minimum 10 s) |
| `idleStallTimeoutSecs` | `180` | Silent upstream stall watchdog timeout (`15` to `3600` s, or `0` to disable; alias `idle_stall_timeout_secs`) |
| `image_model` | `"gemini-4-hydrogen"` | Dispatcher model for Nano Banana |
| `image_effort` | `"low"` | Thinking effort for Nano Banana |
| `sandbox` | `false` | Pass `--sandbox` to `agy acp` |
| `disable_telemetry` | `true` | Pass `--disable-telemetry` to `agy acp` |
| `isolate_gemini_dir` | `true` | Isolate `--gemini-dir` so unrelated user Antigravity settings/MCP servers do not interfere |
| `include_default_customizations` | `false` | Pass `--include-default-customizations=false` for faster boot and smaller baseline prompt |
| `auto_update_check` | `true` | Immediate background startup update check against GitHub Releases (ETag-conditional, no 24h wait) |
| `auto_update` | `true` | Automatically download, SHA-256 verify, and install updates in the background on startup (skipped in git checkouts) |
| `extra_args` | `[]` | Additional flags passed to `agy acp` |

Environment overrides: `AGYRS_OMP_AGY_BIN`, `AGYRS_OMP_ACCOUNT`, `AGYRS_OMP_AUTO_FAILOVER`, `AGYRS_OMP_TOOL_MODE`, `AGYRS_OMP_PERMISSION_MODE`, `AGYRS_OMP_DANGEROUSLY_SKIP_PERMISSIONS`, `AGYRS_OMP_ISOLATE_GEMINI_DIR`, `AGYRS_OMP_NO_UPDATE_CHECK`, `AGYRS_OMP_AUTO_UPDATE`, `AGYRS_OMP_NO_AUTO_UPDATE`, `AGYRS_OMP_GITHUB_TOKEN`, `AGYRS_OMP_BIN`, `AGYRS_OMP_STATE_DIR`, `AGYRS_OMP_LOG`, `AGYRS_OMP_DEBUG=1`.

### Notes

- The local MCP bridge binds only to `127.0.0.1` with a random per-session bearer token verified in constant time.
- `src/prompt_format.rs` rewrites OMP's default identity phrasing before sending it to `agy acp` so Google Cloud Code's consumer OAuth endpoint never enters an HTTP 429 retry loop. For ACP logs, inspect `~/.omp/agent/agyrs-omp/agy-gemini-bridged/antigravity-cli/log/acp-server-*.log`.
- For verbose bridge logs, run: `AGYRS_OMP_DEBUG=1 AGYRS_OMP_LOG=debug omp -e ./plugin/index.js --model antigravity-acp/gemini-4-neon`.
- Restart any open OMP session after updating or rebuilding the Rust binary.

## Development

```bash
npm test
npm run lint
cargo build --release
```

## License

[MIT](LICENSE)
