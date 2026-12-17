# agyRS-omp

A plugin for Oh-My-Pi (`omp`) that connects to Google Antigravity ACP and adds Gemini Nano Banana image generation. Written in Rust.

Mirrors: [GitHub](https://github.com/ve3dy/agyRS-omp) · [GitLab](https://gitlab.com/ve3dy/agyRS-omp)

## What it does

- Lets OMP use Google Antigravity models through `agy acp --stdio`.
- Runs OMP's tools (read, edit, bash, grep, etc.) inside Antigravity turns through a local authenticated MCP bridge.
- Adds the `antigravity_generate_image` tool and `/agyr image` for Nano Banana image generation.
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
./target/release/agyr-omp doctor
```

Or inside OMP:

```text
/agyr doctor
```

The compiled binary is still named `agyr-omp`.

## Use in OMP

```bash
omp --model antigravity-acp/gemini-4-neon
```

Or without linking:

```bash
omp -e ./plugin/index.js --model antigravity-acp/gemini-4-neon
```

Refresh the model cache after updating Antigravity with `/agyr models`.

### OMP commands

| Command | What it does |
| --- | --- |
| `/agyr doctor` (or `/agyr status`) | Show ACP status, models, modes, and active sessions |
| `/agyr models` | Refresh models from `agy acp` |
| `/agyr mode <bridged\|native-acp> [default\|auto-edit\|yolo]` | Change tool and permission mode |
| `/agyr image <prompt>` | Generate an image with Nano Banana |
| `/agyr login [oauth-personal\|gemini-api-key\|agent-platform]` | Log in through `agy acp` |
| `/agyr logout` | Log out |

### CLI

```bash
./target/release/agyr-omp doctor
./target/release/agyr-omp models [--cwd <path>] [--omp-format]
./target/release/agyr-omp image "<prompt>" [-o out.png] [--ref img.png] [--aspect-ratio 16:9] [--style "..."]
```

### Image generation

`antigravity_generate_image` works from any OMP model. Arguments: `prompt` (required), `output_path`, `reference_images`, `aspect_ratio`, `style`.

It runs Antigravity's `image-generator` subagent and returns saved file paths plus inline previews up to 4 MiB. Nano Banana is exposed as a tool, not as a selectable model in the image catalog.

## Modes

- `bridged` (default): OMP tools are used for all file and shell work; Antigravity's built-in workspace tools are denied.
- `native-acp`: Antigravity uses its own tools. `permission_mode` can be `default`, `auto-edit`, or `yolo`.

## Configuration

State is stored in `~/.omp/agent/agyr-omp/` (`config.json` and `models-cache.json`). Set `AGYR_OMP_STATE_DIR` to override it.

`config.json` fields (snake_case; missing fields use defaults):

| Key | Default | Notes |
| --- | --- | --- |
| `agy_bin` | auto | Path to `agy` |
| `app_data_dir` | `"antigravity-cli"` | Passed as `--app_data_dir` to `agy acp` |
| `tool_mode` | `"bridged"` | `"bridged"` or `"native-acp"` |
| `permission_mode` | `"default"` | `"default"`, `"auto-edit"`, or `"yolo"` |
| `batch_coalesce_ms` | `60` | Tool-call batching window (10–500 ms) |
| `tool_call_timeout_secs` | `600` | Bridged tool timeout (minimum 10 s) |
| `image_model` | `"gemini-4-hydrogen"` | Dispatcher model for images |
| `image_effort` | `"low"` | Effort for images |
| `sandbox` | `false` | Pass `--sandbox` to `agy acp` |
| `disable_telemetry` | `false` | Pass `--disable-telemetry` to `agy acp` |
| `extra_args` | `[]` | Extra arguments for `agy acp` |

Environment variables: `AGYR_OMP_AGY_BIN`, `AGYR_OMP_TOOL_MODE`, `AGYR_OMP_PERMISSION_MODE`, `AGYR_OMP_BIN`, `AGYR_OMP_STATE_DIR`, `AGYR_OMP_LOG`, `AGYR_OMP_DEBUG=1`.

## Notes

- The local MCP bridge listens only on `127.0.0.1` and uses a random per-session token.
- `src/runtime.rs` rewrites OMP's default identity phrase before sending it to `agy acp`. Without this, Google's consumer OAuth endpoint returns HTTP 429 and `agy acp` retries forever. If requests hang again, check `~/.gemini/antigravity-cli/log/acp-server-*.log` or use `gemini-api-key` / `agent-platform` auth.
- For debug logs, run: `AGYR_OMP_DEBUG=1 AGYR_OMP_LOG=debug omp -e ./plugin/index.js --model antigravity-acp/gemini-4-neon`.
- Restart any open OMP session after rebuilding the Rust binary.

## Development

```bash
cargo test
cargo build --release
```
