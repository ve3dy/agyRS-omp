# agyRS-omp

A plugin for Oh-My-Pi (`omp`) that connects to Google Antigravity ACP and adds Gemini Nano Banana image generation. Written in Rust.

Mirrors: [GitHub](https://github.com/ve3dy/agyRS-omp) · [GitLab](https://gitlab.com/ve3dy/agyRS-omp)

## What it does

- Lets OMP use Google Antigravity models through `agy acp --stdio` with accurate per-step token & cache counters.
- Runs OMP's tools exclusively (read, edit, bash, grep, LSP, AST, subagents, MCP, etc.) inside Antigravity turns via a local authenticated MCP bridge and a fast Rust `PreToolUse` hook guard that blocks native Antigravity tools.
- Isolates `agy acp` from user Antigravity customizations (`--include-default-customizations=false` + dedicated `--gemini-dir`) for faster boot and lower baseline token overhead.
- Adds the `antigravity_generate_image` tool and `/agyrs image` for Nano Banana image generation.
- Discovers available models and thinking effort levels from `agy acp`.

## Requirements

- Rust 1.85+ (edition 2024)
- Node.js
- Oh-My-Pi (`omp`) with plugin support
- Google Antigravity CLI (`agy`) installed and logged in (`agy` in `PATH` or `~/.local/bin/agy`)

Tested with `agy` 1.5.32 and `omp` 19.7.1.

## Install

From the repo root:

```bash
cargo build --release
omp plugin link .
```

Check that it works:

```bash
./target/release/agyrs-omp doctor
```

Or inside OMP:

```text
/agyrs doctor
```

## Use in OMP

```bash
omp --model antigravity-acp/gemini-4-neon
```

Or without linking:

```bash
omp -e ./plugin/index.js --model antigravity-acp/gemini-4-neon
```

Refresh the model cache after updating Antigravity with `/agyrs models`.

### OMP commands

| Command | What it does |
| --- | --- |
| `/agyrs doctor` (or `/agyrs status`) | Show ACP status, models, modes, and active sessions |
| `/agyrs models` | Refresh models from `agy acp` |
| `/agyrs mode <bridged\|native-acp> [default\|auto-edit\|yolo]` | Change tool and permission mode |
| `/agyrs image <prompt>` | Generate an image with Nano Banana |
| `/agyrs login [oauth-personal\|gemini-api-key\|agent-platform]` | Log in through `agy acp` |
| `/agyrs logout` | Log out |

### CLI

```bash
./target/release/agyrs-omp doctor
./target/release/agyrs-omp models [--cwd <path>] [--omp-format]
./target/release/agyrs-omp image "<prompt>" [-o out.png] [--ref img.png] [--aspect-ratio 16:9] [--style "..."]
```

### Image generation

`antigravity_generate_image` works from any OMP model. Arguments: `prompt` (required), `output_path`, `reference_images`, `aspect_ratio`, `style`.

It runs Antigravity's `image-generator` subagent and returns saved file paths plus inline previews up to 4 MiB. Nano Banana is exposed as a tool, not as a selectable model in the image catalog.

## Modes

- `bridged` (default): OMP tools are used exclusively for all workspace, shell, search, subagent, and extension work. `agyrs-omp` runs `agy acp` in an isolated `--gemini-dir` (`--include-default-customizations=false`) with a fast Rust `PreToolUse` hook (`agyrs-omp hook-guard`) that hard-blocks every native Antigravity tool (including read-only tools like `read_file`).
- `native-acp`: Antigravity uses its own tools. `permission_mode` can be `default`, `auto-edit`, or `yolo`.

## Configuration

State is stored in `~/.omp/agent/agyrs-omp/` (`config.json`, `models-cache.json`, and isolated `agy-gemini-*` dirs). Set `AGYRS_OMP_STATE_DIR` to override it.

`config.json` fields (snake_case; missing fields use defaults):

| Key | Default | Notes |
| --- | --- | --- |
| `agy_bin` | auto | Path to `agy` |
| `app_data_dir` | `"antigravity-cli"` | Passed as `--app_data_dir` to `agy acp` |
| `tool_mode` | `"bridged"` | `"bridged"` or `"native-acp"` |
| `permission_mode` | `"yolo"` | `"yolo"` (default), `"auto-edit"`, or `"default"` |
| `dangerously_skip_permissions` | `true` | Pass `--dangerously-skip-permissions` to `agy acp` (PreToolUse `hook-guard` still blocks native tools in `bridged` mode) |
| `batch_coalesce_ms` | `20` | Tool-call batching window (5–500 ms) |
| `tool_call_timeout_secs` | `600` | Bridged tool timeout (minimum 10 s) |
| `image_model` | `"gemini-4-hydrogen"` | Dispatcher model for images |
| `image_effort` | `"low"` | Effort for images |
| `sandbox` | `false` | Pass `--sandbox` to `agy acp` |
| `disable_telemetry` | `true` | Pass `--disable-telemetry` to `agy acp` |
| `isolate_gemini_dir` | `true` | Isolate `--gemini-dir` & enforce `PreToolUse` hook-guard |
| `include_default_customizations` | `false` | Pass `--include-default-customizations=false` for faster boot & fewer baseline tokens |
| `extra_args` | `[]` | Extra arguments for `agy acp` |

Environment variables: `AGYRS_OMP_AGY_BIN`, `AGYRS_OMP_TOOL_MODE`, `AGYRS_OMP_PERMISSION_MODE`, `AGYRS_OMP_DANGEROUSLY_SKIP_PERMISSIONS`, `AGYRS_OMP_ISOLATE_GEMINI_DIR`, `AGYRS_OMP_BIN`, `AGYRS_OMP_STATE_DIR`, `AGYRS_OMP_LOG`, `AGYRS_OMP_DEBUG=1`.

## Notes

- The local MCP bridge listens only on `127.0.0.1` and uses a random per-session bearer token.
- `src/sync.rs` rewrites OMP's default identity phrase before sending it to `agy acp`. Without this, Google's consumer OAuth endpoint returns HTTP 429 and `agy acp` retries forever. If requests hang again, check `~/.omp/agent/agyrs-omp/agy-gemini-bridged/antigravity-cli/log/acp-server-*.log` or use `gemini-api-key` / `agent-platform` auth.
- Token counters report exact non-overlapping per-step deltas (no cumulative multi-counting across tool rounds and no `thoughtTokens` double-counting).
- For debug logs, run: `AGYRS_OMP_DEBUG=1 AGYRS_OMP_LOG=debug omp -e ./plugin/index.js --model antigravity-acp/gemini-4-neon`.
- Restart any open OMP session after rebuilding the Rust binary.

## Development

```bash
npm test
cargo build --release
```
