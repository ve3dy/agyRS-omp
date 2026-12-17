# Changelog

All notable changes to `agyRS-omp` are documented in this file.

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
