<h1 align="center">
  <img src="assets/readme-banner.png" alt="agyRS-omp — Antigravity ACP for Oh-My-Pi, built in Rust" width="100%">
</h1>

<p align="center">
  <a href="#install"><b>Install</b></a>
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
  Run Google Antigravity models natively inside <a href="https://github.com/can1357/oh-my-pi">Oh-My-Pi</a> with exclusive OMP tool execution, exact token &amp; speed counters, and Nano Banana image generation.
  <br>
  Mirrors: <a href="https://github.com/ve3dy/agyRS-omp">GitHub</a> · <a href="https://gitlab.com/ve3dy/agyRS-omp">GitLab</a>
</p>

## Why agyRS-omp

- **Native OMP feel** — Streams thinking, text, tool calls, `ttft`, `duration`, `reasoningTokens`, and exact non-overlapping per-step token &amp; cache deltas so OMP's `tok/s` speed counter and context bar work like a built-in model.
- **100% OMP tool exclusivity** — Bridges every OMP tool (`read`, `edit`, `write`, `bash`, `grep`, `find`, `glob`, `lsp`, `ast_edit`, `task`, `todo`, `web_search`, extension &amp; MCP tools) over an authenticated loopback HTTP MCP server, paired with a fast Rust `PreToolUse` hook (`agyrs-omp hook-guard`) that hard-blocks every native Antigravity tool including read-only `read_file`.
- **Fast cold boot &amp; lean context** — Isolates `agy acp` in a dedicated `--gemini-dir` with `--include-default-customizations=false`, skips redundant config RPCs, pre-warms the ACP backend on `session_start`, and delta-caches unchanged tool schemas across turns.
- **Zero permission stalls** — Passes `--dangerously-skip-permissions` to `agy acp` by default so OMP stays the sole owner of tool approvals.
- **Nano Banana image generation** — Exposes `antigravity_generate_image` and `/agyrs image` to every model in OMP.
- **Self-updating** — Checks GitHub Releases once every 24 hours and updates in place with SHA-256 verification via `/agyrs update` or `agyrs-omp update`.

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

The installer downloads the SHA-256 verified binary for your platform (`darwin-arm64`, `darwin-x64`, `linux-x64`, `linux-arm64`, `windows-x64`), links the plugin with `omp plugin link`, and caches available models.

To uninstall:

```bash
curl -fsSL https://raw.githubusercontent.com/ve3dy/agyRS-omp/main/install.sh | bash -s -- --uninstall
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
| `/agyrs doctor` (or `/agyrs status`) | Show ACP health, tier, discovered models, active modes, sessions, and update status |
| `/agyrs models` | Refresh models and effort levels from `agy acp` |
| `/agyrs mode <bridged\|native-acp> [yolo\|auto-edit\|default]` | Switch tool execution and permission mode |
| `/agyrs image <prompt>` | Generate an image with Nano Banana |
| `/agyrs update [--check\|--force]` | Check for or install the latest GitHub Release |
| `/agyrs login [oauth-personal\|gemini-api-key\|agent-platform]` | Authenticate through `agy acp` |
| `/agyrs logout` | Sign out of Antigravity ACP |

### CLI

```bash
agyrs-omp doctor
agyrs-omp models [--cwd <path>] [--omp-format]
agyrs-omp image "<prompt>" [-o out.png] [--ref img.png] [--aspect-ratio 16:9] [--style "..."]
agyrs-omp update [--check] [--force]
```

## Modes

- **`bridged`** *(default)* — OMP executes every workspace, shell, search, subagent, memory, and extension tool. `agyrs-omp` runs `agy acp` with `--dangerously-skip-permissions`, `--include-default-customizations=false`, and an isolated `--gemini-dir` whose `PreToolUse` hook (`agyrs-omp hook-guard`) blocks all native Antigravity tools.
- **`native-acp`** — Antigravity executes its own built-in tools. `permission_mode` can be `yolo` *(default)*, `auto-edit`, or `default`.

## Configuration

State lives in `~/.omp/agent/agyrs-omp/` (`config.json`, `models-cache.json`, `update-check.json`, and isolated `agy-gemini-*` directories). Override with `AGYRS_OMP_STATE_DIR`.

| Key | Default | Notes |
| --- | --- | --- |
| `agy_bin` | auto | Path to `agy` binary |
| `app_data_dir` | `"antigravity-cli"` | Passed as `--app_data_dir` to `agy acp` |
| `tool_mode` | `"bridged"` | `"bridged"` or `"native-acp"` |
| `permission_mode` | `"yolo"` | `"yolo"`, `"auto-edit"`, or `"default"` |
| `dangerously_skip_permissions` | `true` | Pass `--dangerously-skip-permissions` to `agy acp` (`hook-guard` still blocks native tools in `bridged` mode) |
| `batch_coalesce_ms` | `20` | Parallel tool-call batching window (5–500 ms) |
| `tool_call_timeout_secs` | `600` | Bridged tool timeout (minimum 10 s) |
| `image_model` | `"gemini-4-hydrogen"` | Dispatcher model for Nano Banana |
| `image_effort` | `"low"` | Thinking effort for Nano Banana |
| `sandbox` | `false` | Pass `--sandbox` to `agy acp` |
| `disable_telemetry` | `true` | Pass `--disable-telemetry` to `agy acp` |
| `isolate_gemini_dir` | `true` | Isolate `--gemini-dir` and install `PreToolUse` `hook-guard` |
| `include_default_customizations` | `false` | Pass `--include-default-customizations=false` for faster boot &amp; smaller baseline prompt |
| `auto_update_check` | `true` | Background 24h update check against GitHub Releases |
| `extra_args` | `[]` | Additional flags passed to `agy acp` |

Environment overrides: `AGYRS_OMP_AGY_BIN`, `AGYRS_OMP_TOOL_MODE`, `AGYRS_OMP_PERMISSION_MODE`, `AGYRS_OMP_DANGEROUSLY_SKIP_PERMISSIONS`, `AGYRS_OMP_ISOLATE_GEMINI_DIR`, `AGYRS_OMP_NO_UPDATE_CHECK`, `AGYRS_OMP_BIN`, `AGYRS_OMP_STATE_DIR`, `AGYRS_OMP_LOG`, `AGYRS_OMP_DEBUG=1`.

### Notes

- The local MCP bridge binds only to `127.0.0.1` with a random per-session bearer token verified in constant time.
- `src/sync.rs` rewrites OMP's default identity phrasing before sending it to `agy acp` so Google Cloud Code's consumer OAuth endpoint never enters an HTTP 429 retry loop. For ACP logs, inspect `~/.omp/agent/agyrs-omp/agy-gemini-bridged/antigravity-cli/log/acp-server-*.log`.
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
