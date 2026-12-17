# agyr-omp

Rust-powered **Google Antigravity ACP** provider and **Gemini Nano Banana** image-generation plugin for **Oh-My-Pi (`omp`)**.

`agyr-omp` connects OMP to Google's official `agy acp --stdio` server while keeping OMP as the source of truth for workspace tools, permissions, models, and sessions.

Mirrors: [GitHub](https://github.com/ve3dy/agyr-omp) · [GitLab](https://gitlab.com/ve3dy/agyr-omp)

## Features

- **Antigravity models inside OMP** — discovers live models and thinking-effort levels from `agy acp` and registers them under the `antigravity-acp` provider.
- **Bridged OMP tools** — every OMP tool (`read`, `edit`, `write`, `bash`, `grep`, `glob`, `find`, `lsp`, `ast_edit`, `debug`, `eval`, `task`, `todo`, `ask`, `web_search`, memory, MCP tools, and custom extensions) runs inside OMP via an authenticated loopback MCP server.
- **Fail-closed permissions** — bridged mode denies Antigravity's built-in workspace tools; native ACP mode supports `default`, `auto-edit`, and `yolo` permission policies.
- **Nano Banana image generation** — exposes Antigravity's provisioned `image-generator` subagent as the `antigravity_generate_image` OMP tool (usable from any OMP model) and as `/agyr image`.
- **Token usage and cancellation** — streams thinking, text, tool calls, usage updates, and maps ACP cancellation back to OMP.

## Requirements

- Rust toolchain with edition 2024 support (Rust 1.85+).
- Node.js for the OMP extension shim (`plugin/index.js`).
- Oh-My-Pi (`omp`) with extension/plugin support.
- Google Antigravity CLI (`agy`) available in `PATH` (or `~/.local/bin/agy`), authenticated with one of the methods advertised by `agy acp`:
  - `oauth-personal` — Google account
  - `gemini-api-key` — Gemini Developer API key
  - `agent-platform` — Gemini Enterprise Agent Platform / Vertex AI ADC

Verified against `agy` 1.5.32 and `omp` 19.7.1.

## Install

From the repository root:

```bash
cargo build --release
omp plugin link .
```

The plugin loads `plugin/index.js` and starts the Rust sidecar automatically. It resolves the sidecar binary in this order:

1. `AGYR_OMP_BIN`
2. `target/release/agyr-omp`
3. `target/debug/agyr-omp`
4. `agyr-omp` from `PATH`

### Test without linking

```bash
omp -e ./plugin/index.js --model antigravity-acp/gemini-4-neon
```

### Verify the provider

```bash
./target/release/agyr-omp doctor
```

Or, inside an OMP session:

```text
/agyr doctor
```

## Use in OMP

Start OMP with any discovered Antigravity model:

```bash
omp --model antigravity-acp/gemini-4-neon
```

Model IDs are discovered from `agy acp`; run `/agyr models` after updating Antigravity to refresh the cache.

### Slash commands

| Command | Description |
| --- | --- |
| `/agyr doctor` (alias `/agyr status`) | Check ACP health, tier, models, mode, active sessions, and Nano Banana status |
| `/agyr models` | Refresh models and thinking-effort levels from `agy acp` |
| `/agyr mode <bridged|native-acp> [default|auto-edit|yolo]` | Switch tool and permission mode |
| `/agyr image <prompt>` | Generate an image with Nano Banana |
| `/agyr login [oauth-personal|gemini-api-key|agent-platform]` | Authenticate through `agy acp` (default: `oauth-personal`) |
| `/agyr logout` | Log out through `agy acp` |

### Image generation tool

Any OMP model can call the `antigravity_generate_image` tool:

| Parameter | Type | Description |
| --- | --- | --- |
| `prompt` | string (required) | Visual prompt or editing brief |
| `output_path` | string (optional) | Destination for the primary image, relative to cwd or absolute |
| `reference_images` | string[] (optional) | Local reference image paths for editing or style guidance |
| `aspect_ratio` | string (optional) | Aspect ratio such as `1:1`, `16:9`, `9:16`, or `4:3` |
| `style` | string (optional) | Additional visual style notes |

The runner dispatches Antigravity's `image-generator` subagent using the configured `image_model` and `image_effort`, returns saved absolute paths, and includes inline image previews for files up to 4 MiB.

CLI equivalent:

```bash
./target/release/agyr-omp image "a neon retro robot" \
  -o out.png \
  --aspect-ratio 16:9 \
  --ref base.png \
  --style "clean studio lighting"
```

## CLI reference

The standalone binary is `target/release/agyr-omp`.

| Command | Description |
| --- | --- |
| `agyr-omp doctor [--cwd <path>]` | Inspect live `agy acp` capabilities, auth methods, tier, and discovered models |
| `agyr-omp models [--cwd <path>] [--omp-format]` | Refresh the model cache and print discovered models; `--omp-format` emits OMP provider model JSON |
| `agyr-omp image "<prompt>" [-o out.png] [--ref img.png]... [--aspect-ratio 16:9] [--style "..."]` | Generate or edit images with Nano Banana |
| `agyr-omp serve` | Run the NDJSON IPC sidecar used by `plugin/index.js` |

## Architecture

```text
OMP host
  ├─ plugin/index.js
  │    registers provider `antigravity-acp`
  │    registers tool `antigravity_generate_image`
  │    registers slash command `/agyr`
  └─ NDJSON over stdio (`agyr-omp serve`)
         │
         ▼
  Rust sidecar (agyr-omp)
    ├─ ACP v1 client ──── Google Antigravity `agy acp --stdio`
    ├─ Loopback Streamable-HTTP MCP bridge (127.0.0.1, ephemeral port)
    ├─ Permission broker
    ├─ Nano Banana image runner
    └─ Model discovery + cache
```

### Request flow

1. OMP calls `streamSimple` with the active model, system prompt, tools, and messages.
2. The JS shim forwards a `start_turn` request to the Rust sidecar over NDJSON.
3. The sidecar reuses or creates an ACP session with `agy acp --stdio` (creating a loopback MCP bridge in `bridged` mode).
4. Antigravity's MCP tool calls are surfaced to OMP as tool calls. OMP executes them and sends results back to resume the same in-flight ACP prompt.
5. Thinking deltas, text deltas, usage, and completion events stream back to OMP.

The sidecar maps each OMP session to a managed ACP session, preserves synced message prefixes, batches parallel tool calls, and cancels in-flight ACP prompts when OMP aborts or rewinds.

### Tool modes

| `tool_mode` | Behavior |
| --- | --- |
| `bridged` (default) | OMP tools are exposed to Antigravity through the MCP server named `omp` as `omp_*` tools. Antigravity's built-in workspace tools are denied so OMP executes every workspace action. |
| `native-acp` | Antigravity uses its own built-in tools directly. Permission requests follow `permission_mode` and are forwarded to OMP's UI when confirmation is required. |

In `native-acp` mode:

| `permission_mode` | Behavior |
| --- | --- |
| `default` | Ask OMP before approving native ACP tool requests |
| `auto-edit` | Auto-approve read/search/edit/write tools; ask for shell and other tools |
| `yolo` | Auto-approve all ACP permission requests |

## Configuration

State is stored in `~/.omp/agent/agyr-omp/` (override with `AGYR_OMP_STATE_DIR`):

- `config.json` — plugin configuration. Missing fields use defaults.
- `models-cache.json` — last discovered model list, loaded synchronously by the JS shim at startup.

`config.json` fields use snake_case:

| Key | Default | Description |
| --- | --- | --- |
| `agy_bin` | `null` (auto-detect) | Path to the `agy` executable |
| `app_data_dir` | `"antigravity-cli"` | Passed to `agy acp` as `--app_data_dir=<value>` |
| `tool_mode` | `"bridged"` | `"bridged"` or `"native-acp"` |
| `permission_mode` | `"default"` | `"default"`, `"auto-edit"`, or `"yolo"` |
| `batch_coalesce_ms` | `60` | Wait window for grouping parallel bridged tool calls (clamped to 10–500 ms) |
| `tool_call_timeout_secs` | `600` | Timeout for bridged MCP tool calls (minimum 10 s) |
| `image_model` | `"gemini-4-hydrogen"` | Dispatcher model used by the image runner |
| `image_effort` | `"low"` | Thinking effort used by the image runner |
| `sandbox` | `false` | Pass `--sandbox` to `agy acp` |
| `disable_telemetry` | `false` | Pass `--disable-telemetry` to `agy acp` |
| `extra_args` | `[]` | Additional arguments appended to `agy acp` |

Example `config.json`:

```json
{
  "tool_mode": "bridged",
  "permission_mode": "default",
  "batch_coalesce_ms": 60,
  "tool_call_timeout_secs": 600
}
```

### Environment variables

| Variable | Description |
| --- | --- |
| `AGYR_OMP_STATE_DIR` | Override the state directory for `config.json` and `models-cache.json` |
| `AGYR_OMP_AGY_BIN` | Path to the `agy` executable (overrides `agy_bin`) |
| `AGYR_OMP_TOOL_MODE` | `bridged` or `native-acp` (overrides `tool_mode`) |
| `AGYR_OMP_PERMISSION_MODE` | `default`, `auto-edit`, or `yolo` (overrides `permission_mode`) |
| `AGYR_OMP_BIN` | Path to the Rust sidecar binary used by the JS shim |
| `AGYR_OMP_LOG` | Rust sidecar tracing filter (default: `warn`; e.g. `debug`) |
| `AGYR_OMP_DEBUG=1` | Forward sidecar stderr logs through the JS shim |

## Security notes

- The MCP bridge binds to `127.0.0.1` on an ephemeral port and uses a per-session random 256-bit bearer token.
- In `bridged` mode, Antigravity's native workspace tools are denied; only bridged `omp` MCP calls and the Nano Banana subagent are allowed.
- The standalone image runner only permits the `image-generator` subagent, plus `read_file` requests for explicitly supplied reference images.
- OAuth tokens and API keys remain managed by `agy`; `agyr-omp` stores no credentials.

## Compatibility notes

Google Cloud Code's consumer OAuth endpoint rejects requests whose appended system prompt contains OMP's default identity sentence with HTTP `429 RESOURCE_EXHAUSTED`. `agy acp` retries that error indefinitely without emitting an ACP error, which can leave OMP showing `Working...` with no reply.

To keep consumer OAuth sessions working, `src/runtime.rs` rewrites only that identity phrasing, case-insensitively, before forwarding OMP's system prompt:

```text
"omp's trusted coding assistant" → "the trusted coding assistant for omp"
```

All other system-prompt text and tool-bridge directives are preserved. If request behavior changes after an Antigravity update, check the newest log at `~/.gemini/antigravity-cli/log/acp-server-*.log` (or under your configured `app_data_dir`). Using `gemini-api-key` or `agent-platform` authentication avoids the consumer OAuth path entirely.

## Troubleshooting

- **Stuck on `Working...`**: run `/agyr doctor` or `./target/release/agyr-omp doctor`. If authentication is valid, inspect the newest `agy` ACP log. For verbose bridge logs, run:
  ```bash
  AGYR_OMP_DEBUG=1 AGYR_OMP_LOG=debug omp -e ./plugin/index.js --model antigravity-acp/gemini-4-neon
  ```
- **`agy` not found**: install Antigravity CLI or set `agy_bin` / `AGYR_OMP_AGY_BIN`.
- **New models are missing**: run `/agyr models` or `./target/release/agyr-omp models` to refresh `models-cache.json`, then restart OMP.
- **Plugin is not loading**: run `omp plugin link .` from the repository root, or test with `omp -e ./plugin/index.js`.
- **Changes to the Rust sidecar are not taking effect**: restart any open OMP session so the rebuilt `target/release/agyr-omp` binary is loaded.

## Development

```text
src/
  main.rs            CLI entrypoint
  acp/               ACP client, protocol types, and JSON-RPC connection
  mcp/               Loopback MCP server and OMP tool bridge
  config.rs          Configuration, model cache, and model conversion
  ipc.rs             NDJSON IPC dispatcher (`serve`)
  nano_banana.rs     Nano Banana image-generation runner
  permissions.rs     Tool/permission evaluation
  runtime.rs         Session lifecycle, turn streaming, and prompt handling
plugin/
  index.js           OMP ExtensionAPI shim
```

Build and test:

```bash
cargo build --release
cargo test
```
