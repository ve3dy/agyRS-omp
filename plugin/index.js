import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { fileURLToPath } from "node:url";

const PROVIDER_ID = "antigravity-acp";
const CUSTOM_API_ID = "antigravity-acp-v1";
const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..");

function loadCachedModelsSync() {
  const stateDir =
    process.env.AGYRS_OMP_STATE_DIR ||
    path.join(os.homedir(), ".omp", "agent", "agyrs-omp");
  const cachePath = path.join(stateDir, "models-cache.json");
  try {
    const raw = fs.readFileSync(cachePath, "utf8");
    const parsed = JSON.parse(raw);
    if (Array.isArray(parsed?.models) && parsed.models.length > 0) {
      return parsed.models.map((m) => {
        const obj = {
          id: m.id,
          name: `${m.name} (Antigravity ACP)`,
          api: CUSTOM_API_ID,
          reasoning: Boolean(m.reasoning ?? true),
          input: m.supportsImages === false ? ["text"] : ["text", "image"],
          cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
          contextWindow: Number(m.contextWindow || 1048576),
          maxTokens: Number(m.maxTokens || 65536),
        };
        if (Array.isArray(m.efforts) && m.efforts.length > 0) {
          obj.thinking = { mode: "effort", efforts: m.efforts };
        }
        return obj;
      });
    }
  } catch {}
  return null;
}

function resolveSidecarBinary() {
  const candidates = [
    process.env.AGYRS_OMP_BIN,
    path.join(REPO_ROOT, "target", "release", "agyrs-omp"),
    path.join(REPO_ROOT, "target", "debug", "agyrs-omp"),
    "agyrs-omp",
  ].filter(Boolean);

  for (const candidate of candidates) {
    if (candidate === "agyrs-omp") return candidate;
    try {
      fs.accessSync(candidate, fs.constants.X_OK);
      return candidate;
    } catch {}
  }
  return path.join(REPO_ROOT, "target", "release", "agyrs-omp");
}

class AssistantEventStream {
  constructor() {
    this._queue = [];
    this._waiters = [];
    this._done = false;
    this._resolved = false;
    this._resultPromise = new Promise((resolve) => {
      this._resolveResult = resolve;
    });
  }

  push(event) {
    if (event.type === "done" && !this._resolved) {
      this._resolved = true;
      this._resolveResult(event.message);
    } else if (event.type === "error" && !this._resolved) {
      this._resolved = true;
      this._resolveResult(event.error);
    }
    if (this._waiters.length > 0) {
      this._waiters.shift()({ value: event, done: false });
    } else {
      this._queue.push(event);
    }
  }

  end(finalMsg) {
    this._done = true;
    if (finalMsg && !this._resolved) {
      this._resolved = true;
      this._resolveResult(finalMsg);
    }
    while (this._waiters.length > 0) {
      this._waiters.shift()({ value: undefined, done: true });
    }
  }

  result() {
    return this._resultPromise;
  }

  [Symbol.asyncIterator]() {
    return {
      next: () => {
        if (this._queue.length > 0) {
          return Promise.resolve({ value: this._queue.shift(), done: false });
        }
        if (this._done) {
          return Promise.resolve({ value: undefined, done: true });
        }
        return new Promise((resolve) => this._waiters.push(resolve));
      },
    };
  }
}

class RustBridgeClient {
  constructor(onEvent) {
    this._onEvent = onEvent;
    this._proc = null;
    this._rl = null;
    this._nextReqId = 1;
    this._pending = new Map();
    this._turnListeners = new Map();
    this._exitHandlerInstalled = false;
  }

  _ensureRunning() {
    if (this._proc && this._proc.exitCode === null && !this._proc.killed) {
      return;
    }
    const bin = resolveSidecarBinary();
    const child = spawn(bin, ["serve"], {
      stdio: ["pipe", "pipe", "pipe"],
      env: process.env,
    });
    this._proc = child;

    child.stderr.on("data", (chunk) => {
      if (process.env.AGYRS_OMP_DEBUG === "1") {
        process.stderr.write(chunk);
      }
    });

    const rl = readline.createInterface({ input: child.stdout, crlfDelay: Infinity });
    this._rl = rl;
    rl.on("line", (line) => {
      const trimmed = line.trim();
      if (!trimmed) return;
      let msg;
      try {
        msg = JSON.parse(trimmed);
      } catch {
        return;
      }

      if (msg.reqId !== undefined) {
        const entry = this._pending.get(msg.reqId);
        if (entry) {
          this._pending.delete(msg.reqId);
          if (msg.ok) entry.resolve(msg.result);
          else entry.reject(new Error(msg.error || "Rust bridge error"));
        }
        return;
      }

      if (msg.event === "turn_event" && msg.payload) {
        const turnId = msg.payload.turn_id;
        const listener = this._turnListeners.get(turnId);
        if (listener) listener(msg.payload);
        return;
      }

      if (this._onEvent) {
        this._onEvent(msg);
      }
    });

    child.on("exit", (code, signal) => {
      const err = new Error(`agyrs-omp sidecar exited (code=${code}, signal=${signal})`);
      for (const [, entry] of this._pending) {
        entry.reject(err);
      }
      this._pending.clear();
      for (const [turnId, listener] of this._turnListeners) {
        listener({ kind: "error", turn_id: turnId, message: err.message, aborted: false });
      }
      this._turnListeners.clear();
      if (this._proc === child) {
        this._proc = null;
      }
    });

    if (!this._exitHandlerInstalled) {
      this._exitHandlerInstalled = true;
      process.once("exit", () => {
        try {
          this._proc?.kill("SIGTERM");
        } catch {}
      });
    }
  }

  request(cmd, payload = {}) {
    this._ensureRunning();
    const reqId = this._nextReqId++;
    return new Promise((resolve, reject) => {
      this._pending.set(reqId, { resolve, reject });
      const line = JSON.stringify({ cmd, reqId, ...payload }) + "\n";
      this._proc.stdin.write(line, (err) => {
        if (err) {
          this._pending.delete(reqId);
          reject(err);
        }
      });
    });
  }

  notify(cmd, payload = {}) {
    if (!this._proc || this._proc.exitCode !== null || this._proc.killed) return;
    try {
      this._proc.stdin.write(JSON.stringify({ cmd, ...payload }) + "\n");
    } catch {}
  }

  onTurn(turnId, listener) {
    this._turnListeners.set(turnId, listener);
  }

  offTurn(turnId) {
    this._turnListeners.delete(turnId);
  }

  async shutdown() {
    if (!this._proc || this._proc.exitCode !== null || this._proc.killed) return;
    try {
      await Promise.race([
        this.request("shutdown"),
        new Promise((r) => setTimeout(r, 1500)),
      ]);
    } catch {}
    try {
      this._rl?.close();
      this._proc?.kill("SIGTERM");
    } catch {}
    this._proc = null;
  }
}

function emptyUsage() {
  return {
    input: 0,
    output: 0,
    cacheRead: 0,
    cacheWrite: 0,
    totalTokens: 0,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
}

function mapUsage(u) {
  if (!u) return emptyUsage();
  const input = Number(u.inputTokens || 0);
  const output = Number(u.outputTokens || 0) + Number(u.thoughtTokens || 0);
  const cacheRead = Number(u.cachedReadTokens || 0);
  const cacheWrite = Number(u.cachedWriteTokens || 0);
  const totalTokens = Number(u.totalTokens || input + output);
  return {
    input,
    output,
    cacheRead,
    cacheWrite,
    totalTokens,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
}

function formatImageToolResult(res) {
  const content = [];
  const paths = Array.isArray(res?.savedPaths) ? res.savedPaths : [];
  if (paths.length > 0) {
    content.push({
      type: "text",
      text: `Generated ${paths.length} image(s) with Antigravity Nano Banana:\n${paths.map((p) => `- ${p}`).join("\n")}`,
    });
  } else {
    content.push({
      type: "text",
      text: res?.rawText || "Image generation completed, but no local image file path was detected.",
    });
  }
  if (Array.isArray(res?.images)) {
    for (const img of res.images) {
      if (img?.data && img?.mimeType) {
        content.push({
          type: "image",
          data: img.data,
          mimeType: img.mimeType,
        });
      }
    }
  }
  return {
    content,
    details: { savedPaths: paths },
  };
}

export default async function agyrsOmpExtension(pi) {
  let latestCtx = null;
  let turnCounter = 0;

  const bridge = new RustBridgeClient(async (msg) => {
    if (msg.event === "permission_request") {
      let allowed = false;
      try {
        if (latestCtx && latestCtx.hasUI !== false && typeof latestCtx.ui?.confirm === "function") {
          const summary = (msg.summary || "").slice(0, 400);
          allowed = Boolean(await latestCtx.ui.confirm(msg.title || msg.toolName, summary));
        }
      } catch {
        allowed = false;
      }
      bridge.notify("permission_reply", { permissionId: msg.permissionId, allowed });
    }
  });

  function streamSimple(model, context, options = {}) {
    const stream = new AssistantEventStream();
    const turnId = `t_${Date.now()}_${++turnCounter}`;

    const partial = {
      role: "assistant",
      content: [],
      api: model.api,
      provider: model.provider,
      model: model.id,
      usage: emptyUsage(),
      stopReason: "stop",
      timestamp: Date.now(),
    };

    let started = false;
    let openKind = null; // "thinking" | "text" | null
    let openIdx = -1;
    let finished = false;

    const ensureStart = () => {
      if (!started) {
        started = true;
        stream.push({ type: "start", partial: { ...partial, content: [...partial.content] } });
      }
    };

    const closeOpenBlock = () => {
      if (openKind === "thinking" && openIdx >= 0) {
        const blk = partial.content[openIdx];
        stream.push({
          type: "thinking_end",
          contentIndex: openIdx,
          content: blk.thinking,
          partial: { ...partial, content: [...partial.content] },
        });
      } else if (openKind === "text" && openIdx >= 0) {
        const blk = partial.content[openIdx];
        stream.push({
          type: "text_end",
          contentIndex: openIdx,
          content: blk.text,
          partial: { ...partial, content: [...partial.content] },
        });
      }
      openKind = null;
      openIdx = -1;
    };

    const cleanup = () => {
      bridge.offTurn(turnId);
      if (options.signal && onAbort) {
        options.signal.removeEventListener("abort", onAbort);
      }
    };

    const onAbort = () => {
      bridge.notify("cancel_turn", { turnId });
    };
    if (options.signal) {
      if (options.signal.aborted) {
        queueMicrotask(() => {
          partial.stopReason = "aborted";
          partial.errorMessage = "Aborted";
          stream.push({ type: "error", reason: "aborted", error: { ...partial } });
          stream.end({ ...partial });
        });
        return stream;
      }
      options.signal.addEventListener("abort", onAbort, { once: true });
    }

    bridge.onTurn(turnId, (ev) => {
      if (finished) return;
      switch (ev.kind) {
        case "thinking_delta": {
          ensureStart();
          if (openKind !== "thinking") {
            closeOpenBlock();
            openKind = "thinking";
            openIdx = partial.content.length;
            partial.content.push({ type: "thinking", thinking: "" });
            stream.push({
              type: "thinking_start",
              contentIndex: openIdx,
              partial: { ...partial, content: [...partial.content] },
            });
          }
          partial.content[openIdx].thinking += ev.delta;
          stream.push({
            type: "thinking_delta",
            contentIndex: openIdx,
            delta: ev.delta,
            partial: { ...partial, content: [...partial.content] },
          });
          break;
        }
        case "text_delta": {
          ensureStart();
          if (openKind !== "text") {
            closeOpenBlock();
            openKind = "text";
            openIdx = partial.content.length;
            partial.content.push({ type: "text", text: "" });
            stream.push({
              type: "text_start",
              contentIndex: openIdx,
              partial: { ...partial, content: [...partial.content] },
            });
          }
          partial.content[openIdx].text += ev.delta;
          stream.push({
            type: "text_delta",
            contentIndex: openIdx,
            delta: ev.delta,
            partial: { ...partial, content: [...partial.content] },
          });
          break;
        }
        case "tool_call": {
          ensureStart();
          closeOpenBlock();
          const idx = partial.content.length;
          const args = ev.arguments && typeof ev.arguments === "object" ? ev.arguments : {};
          const tc = { type: "toolCall", id: ev.id, name: ev.name, arguments: args };
          partial.content.push({ type: "toolCall", id: ev.id, name: ev.name, arguments: {} });
          stream.push({
            type: "toolcall_start",
            contentIndex: idx,
            partial: { ...partial, content: [...partial.content] },
          });
          const serialized = JSON.stringify(args);
          partial.content[idx] = tc;
          stream.push({
            type: "toolcall_delta",
            contentIndex: idx,
            delta: serialized,
            partial: { ...partial, content: [...partial.content] },
          });
          stream.push({
            type: "toolcall_end",
            contentIndex: idx,
            toolCall: tc,
            partial: { ...partial, content: [...partial.content] },
          });
          break;
        }
        case "usage": {
          partial.usage = mapUsage(ev.usage);
          break;
        }
        case "done": {
          finished = true;
          ensureStart();
          closeOpenBlock();
          partial.usage = mapUsage(ev.usage);
          partial.stopReason = ev.stop_reason || "stop";
          const finalMsg = { ...partial, content: [...partial.content] };
          stream.push({ type: "done", reason: finalMsg.stopReason, message: finalMsg });
          stream.end(finalMsg);
          cleanup();
          break;
        }
        case "error": {
          finished = true;
          ensureStart();
          closeOpenBlock();
          const reason = ev.aborted ? "aborted" : "error";
          partial.stopReason = reason;
          partial.errorMessage = ev.message || "Antigravity ACP error";
          const errMsg = { ...partial, content: [...partial.content] };
          stream.push({ type: "error", reason, error: errMsg });
          stream.end(errMsg);
          cleanup();
          break;
        }
      }
    });

    const resolvedCwd =
      options.cwd ||
      (typeof options.getCwd === "function" ? options.getCwd() : null) ||
      pi.cwd ||
      process.cwd();

    const tools = Array.isArray(context?.tools)
      ? context.tools.map((t) => ({
          name: t.name,
          description: t.description || "",
          parameters: t.parameters || { type: "object", properties: {} },
        }))
      : [];

    const turnParams = {
      turnId,
      sessionId: options.sessionId || "default-omp-session",
      modelId: model.id,
      reasoning: options.reasoning || null,
      disableReasoning: Boolean(options.disableReasoning || options.forceReasoningOff),
      cwd: resolvedCwd,
      systemPrompt: context?.systemPrompt || null,
      tools,
      messages: Array.isArray(context?.messages) ? context.messages : [],
    };

    bridge.request("start_turn", { params: turnParams }).catch((err) => {
      if (finished) return;
      finished = true;
      partial.stopReason = "error";
      partial.errorMessage = String(err?.message || err);
      const errMsg = { ...partial, content: [...partial.content] };
      stream.push({ type: "error", reason: "error", error: errMsg });
      stream.end(errMsg);
      cleanup();
    });

    return stream;
  }

  function registerWithModels(models) {
    pi.registerProvider(PROVIDER_ID, {
      api: CUSTOM_API_ID,
      baseUrl: "http://127.0.0.1:1",
      apiKey: "antigravity-acp",
      models,
      streamSimple,
    });
  }

  // Register cached models synchronously at t=0ms so OMP's --model / model picker
  // sees every Antigravity model immediately; lazily spawn the Rust sidecar on demand
  // (or via init if no cache exists yet).
  const cachedModels = loadCachedModelsSync();
  if (cachedModels && cachedModels.length > 0) {
    registerWithModels(cachedModels);
  } else {
    try {
      const initInfo = await bridge.request("init");
      registerWithModels(initInfo.models || []);
    } catch (err) {
      pi.logger?.warn?.(`[agyrs-omp] failed to start Rust bridge: ${err?.message || err}`);
      return;
    }
  }

  // Register Nano Banana 3 image generation tool (usable by ANY model in OMP!)
  const T = pi.typebox?.Type;
  if (T && typeof pi.registerTool === "function") {
    pi.registerTool({
      name: "antigravity_generate_image",
      label: "Antigravity Nano Banana",
      description:
        "Generate or edit an image using Google Antigravity's provisioned Gemini Nano Banana model (`image-generator` via `agy acp`). Returns the saved local image path(s) and inline preview.",
      parameters: T.Object({
        prompt: T.String({
          description: "Detailed visual prompt or editing brief for Nano Banana.",
        }),
        output_path: T.Optional(
          T.String({
            description:
              "Optional destination path (relative to cwd or absolute, e.g. 'assets/hero.png') where the primary generated image will be copied.",
          })
        ),
        reference_images: T.Optional(
          T.Array(T.String(), {
            description: "Optional local file paths to reference images for editing or style guidance.",
          })
        ),
        aspect_ratio: T.Optional(
          T.String({
            description: "Optional aspect ratio such as '1:1', '16:9', '9:16', or '4:3'.",
          })
        ),
        style: T.Optional(
          T.String({
            description: "Optional visual style direction notes.",
          })
        ),
      }),
      async execute(_toolCallId, params, _signal, _onUpdate, ctx) {
        const cwd = ctx?.cwd || pi.cwd || process.cwd();
        const res = await bridge.request("generate_image", {
          params: {
            prompt: params.prompt,
            outputPath: params.output_path || null,
            referenceImages: params.reference_images || [],
            aspectRatio: params.aspect_ratio || null,
            style: params.style || null,
            cwd,
          },
        });
        return formatImageToolResult(res);
      },
    });
  }

  // Slash command: /agyrs <doctor|models|mode|image|login|logout>
  if (typeof pi.registerCommand === "function") {
    pi.registerCommand("agyrs", {
      description: "Manage Antigravity ACP Rust bridge (doctor|models|mode|image|login|logout)",
      async handler(args, ctx) {
        latestCtx = ctx || latestCtx;
        const notify = (msg) => {
          if (ctx?.ui?.notify) ctx.ui.notify(msg);
          else console.error(msg);
        };
        const raw = String(args || "").trim();
        const parts = raw ? raw.split(/\s+/) : ["doctor"];
        const sub = parts[0].toLowerCase();

        try {
          if (sub === "doctor" || sub === "status") {
            const report = await bridge.request("doctor", { cwd: pi.cwd || process.cwd() });
            notify(
              [
                `agyrs-omp OK (${report.agentInfo?.name || "Antigravity ACP"} v${report.agentInfo?.version || "?"})`,
                `Tier: ${report.tierName || "unknown"} | Models: ${report.modelCount}`,
                `Mode: tool=${report.toolMode}, permission=${report.permissionMode} | Active sessions: ${report.activeSessions}`,
                `Nano Banana: available via ${report.nanoBanana?.via} (dispatcher: ${report.nanoBanana?.dispatcherModel})`,
              ].join("\n")
            );
          } else if (sub === "models") {
            const res = await bridge.request("refresh_models", { cwd: pi.cwd || process.cwd() });
            registerWithModels(res.models || []);
            notify(`Refreshed ${res.count} Antigravity ACP models (tier: ${res.tierName || "unknown"}).`);
          } else if (sub === "mode") {
            const toolMode = parts[1];
            const permissionMode = parts[2];
            if (!toolMode) {
              notify("Usage: /agyrs mode <bridged|native-acp> [default|auto-edit|yolo]");
              return;
            }
            const updated = await bridge.request("set_config", {
              toolMode,
              ...(permissionMode ? { permissionMode } : {}),
            });
            notify(
              `Updated agyrs-omp config: toolMode=${updated.tool_mode}, permissionMode=${updated.permission_mode}`
            );
          } else if (sub === "image") {
            const prompt = raw.slice(sub.length).trim();
            if (!prompt) {
              notify("Usage: /agyrs image <prompt>");
              return;
            }
            notify("Generating image with Antigravity Nano Banana...");
            const res = await bridge.request("generate_image", {
              params: { prompt, cwd: pi.cwd || process.cwd() },
            });
            const paths = res.savedPaths || [];
            notify(
              paths.length
                ? `Nano Banana saved:\n${paths.join("\n")}`
                : res.rawText || "Image generation finished."
            );
          } else if (sub === "login") {
            const method = parts[1] || "oauth-personal";
            await bridge.request("login", { method });
            notify(`Authenticated with Antigravity ACP (${method}).`);
          } else if (sub === "logout") {
            await bridge.request("logout");
            notify("Logged out of Antigravity ACP.");
          } else {
            notify(
              "Commands: /agyrs doctor | /agyrs models | /agyrs mode <bridged|native-acp> [default|auto-edit|yolo] | /agyrs image <prompt> | /agyrs login [method] | /agyrs logout"
            );
          }
        } catch (err) {
          notify(`[agyrs-omp] Error: ${err?.message || err}`);
        }
      },
    });
  }

  // Track active UI context & ensure clean shutdown
  pi.on("session_start", (_event, ctx) => {
    latestCtx = ctx || latestCtx;
  });
  pi.on("agent_start", (_event, ctx) => {
    latestCtx = ctx || latestCtx;
  });
  pi.on("session_shutdown", async () => {
    await bridge.shutdown();
  });
}
