import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { fileURLToPath } from "node:url";

export const PROVIDER_ID = "antigravity-acp";
export const CUSTOM_API_ID = "antigravity-acp-v1";
const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..");

export const FALLBACK_MODELS = [
  {
    id: "gemini-4-neon",
    name: "Gemini 4 Neon",
    efforts: ["low", "medium", "high", "xhigh"],
    contextWindow: 1048576,
    maxTokens: 65536,
    reasoning: true,
    supportsImages: true,
  },
  {
    id: "gemini-4-carbon",
    name: "Gemini 4 Carbon",
    efforts: ["low", "medium", "high"],
    contextWindow: 1048576,
    maxTokens: 65536,
    reasoning: true,
    supportsImages: true,
  },
  {
    id: "gemini-4-hydrogen",
    name: "Gemini 4 Hydrogen",
    efforts: ["low", "medium", "high", "xhigh"],
    contextWindow: 1048576,
    maxTokens: 65536,
    reasoning: true,
    supportsImages: true,
  },
];

export function normalizeCachedModel(m) {
  const obj = {
    id: m.id,
    name: m.name?.endsWith("(Antigravity ACP)") ? m.name : `${m.name || m.id} (Antigravity ACP)`,
    api: CUSTOM_API_ID,
    reasoning: Boolean(m.reasoning ?? true),
    promptCache: true,
    input: m.supportsImages === false ? ["text"] : ["text", "image"],
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    contextWindow: Number(m.contextWindow || 1048576),
    maxTokens: Number(m.maxTokens || 65536),
  };
  if (Array.isArray(m.efforts) && m.efforts.length > 0) {
    obj.thinking = { mode: "effort", efforts: m.efforts };
  }
  return obj;
}

function loadCachedModelsSync() {
  const stateDir =
    process.env.AGYRS_OMP_STATE_DIR ||
    path.join(os.homedir(), ".omp", "agent", "agyrs-omp");
  const cachePath = path.join(stateDir, "models-cache.json");
  try {
    const raw = fs.readFileSync(cachePath, "utf8");
    const parsed = JSON.parse(raw);
    if (Array.isArray(parsed?.models) && parsed.models.length > 0) {
      return parsed.models.map(normalizeCachedModel);
    }
  } catch {}
  return null;
}

function resolveSidecarBinary() {
  const exeName = process.platform === "win32" ? "agyrs-omp.exe" : "agyrs-omp";
  const stateDir =
    process.env.AGYRS_OMP_STATE_DIR ||
    path.join(os.homedir(), ".omp", "agent", "agyrs-omp");
  const candidates = [
    process.env.AGYRS_OMP_BIN,
    path.join(REPO_ROOT, "bin", exeName),
    path.join(REPO_ROOT, "target", "release", exeName),
    path.join(REPO_ROOT, "target", "debug", exeName),
    path.join(stateDir, "bin", exeName),
    exeName,
  ].filter(Boolean);

  for (const candidate of candidates) {
    if (candidate === exeName) return candidate;
    try {
      fs.accessSync(candidate, fs.constants.X_OK);
      return candidate;
    } catch {}
  }
  return path.join(REPO_ROOT, "target", "release", exeName);
}

export class AssistantEventStream {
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
  constructor(onEvent, onReset) {
    this._onEvent = onEvent;
    this._onReset = onReset;
    this._proc = null;
    this._rl = null;
    this._nextReqId = 1;
    this._pending = new Map();
    this._turnListeners = new Map();
    this._exitHandlerInstalled = false;
  }

  _failAll(err, child) {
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
    if (this._onReset) {
      this._onReset();
    }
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

    child.on("error", (spawnErr) => {
      const err = new Error(
        `Failed to start agyrs-omp sidecar (${bin}): ${spawnErr?.message || spawnErr}. Run 'cargo build --release' in ${REPO_ROOT}.`
      );
      this._failAll(err, child);
    });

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
      this._failAll(err, child);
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
      if (!this._proc || !this._proc.stdin || this._proc.stdin.destroyed) {
        reject(new Error("agyrs-omp sidecar stdin is unavailable"));
        return;
      }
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

export function emptyUsage() {
  return {
    input: 0,
    output: 0,
    cacheRead: 0,
    cacheWrite: 0,
    totalTokens: 0,
    reasoningTokens: 0,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
}

/**
 * Map ACP `AcpUsage` (per-step delta emitted by Rust `UsageTracker`) into OMP's `Usage` shape.
 * Verified empirically against `agy acp`: `outputTokens` ALREADY includes `thoughtTokens`,
 * and `totalTokens = inputTokens + cachedReadTokens + cachedWriteTokens + outputTokens`.
 */
export function mapUsage(u) {
  if (!u) return emptyUsage();
  const input = Number(u.inputTokens || 0);
  const rawOutput = Number(u.outputTokens || 0);
  const thought = Number(u.thoughtTokens || 0);
  const output = rawOutput > 0 ? rawOutput : thought;
  const cacheRead = Number(u.cachedReadTokens || 0);
  const cacheWrite = Number(u.cachedWriteTokens || 0);
  const computedTotal = input + output + cacheRead + cacheWrite;
  const rawTotal = Number(u.totalTokens || 0);
  const totalTokens = rawTotal >= computedTotal ? rawTotal : computedTotal;
  return {
    input,
    output,
    cacheRead,
    cacheWrite,
    totalTokens,
    reasoningTokens: thought,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
  };
}

/** Deep-clone content block objects so queued stream events are never mutated retroactively. */
export function snapshotPartial(partial) {
  return {
    ...partial,
    usage: { ...partial.usage, cost: { ...partial.usage.cost } },
    content: partial.content.map((blk) =>
      blk.type === "toolCall"
        ? { ...blk, arguments: blk.arguments }
        : { ...blk }
    ),
  };
}

/** Fast structural signature for `context.tools` to skip re-sending unchanged 1 MB schemas over IPC. */
export function buildToolsSignature(tools) {
  if (!Array.isArray(tools) || tools.length === 0) return "0";
  let acc = `${tools.length}:`;
  for (let i = 0; i < tools.length; i++) {
    const t = tools[i];
    const desc = typeof t.description === "string" ? t.description : "";
    acc += `${t.name}|${desc.length};`;
  }
  return acc;
}

export function buildSystemPromptSignature(sp) {
  if (!sp) return "";
  if (typeof sp === "string") return `s:${sp.length}:${sp.slice(0, 64)}:${sp.slice(-64)}`;
  try {
    const raw = JSON.stringify(sp);
    return `j:${raw.length}:${raw.slice(0, 64)}:${raw.slice(-64)}`;
  } catch {
    return String(sp);
  }
}

export function formatImageToolResult(res) {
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

function resolveDeadlineMs(deadline) {
  if (deadline == null) return null;
  if (typeof deadline === "number" && Number.isFinite(deadline)) {
    return Math.max(0, deadline - Date.now());
  }
  if (deadline instanceof Date) {
    return Math.max(0, deadline.getTime() - Date.now());
  }
  return null;
}

export default async function agyrsOmpExtension(pi) {
  let latestCtx = null;
  let activeSessionId = null;
  let turnCounter = 0;
  // Per-session IPC delta cache: avoids re-serializing unchanged 1 MB tool schemas every turn.
  const sessionIpcCache = new Map();

  const bridge = new RustBridgeClient(
    async (msg) => {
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
    },
    () => {
      sessionIpcCache.clear();
    }
  );

  function streamSimple(model, context, options = {}) {
    const stream = new AssistantEventStream();
    const turnId = `t_${Date.now()}_${++turnCounter}`;
    const turnStartMs = performance.now();

    const partial = {
      role: "assistant",
      content: [],
      api: model.api,
      provider: model.provider,
      model: model.id,
      responseId: turnId,
      usage: emptyUsage(),
      stopReason: "stop",
      timestamp: Date.now(),
    };

    let started = false;
    let firstTokenMs = null;
    let openKind = null; // "thinking" | "text" | null
    let openIdx = -1;
    let thinkingStartMs = null;
    let finished = false;
    let deadlineTimer = null;

    const abortSignals = [options.signal, options.stallSignal, options.detachSignal].filter(Boolean);

    const markFirstToken = () => {
      if (firstTokenMs === null) {
        firstTokenMs = performance.now();
        partial.ttft = Math.max(0, firstTokenMs - turnStartMs);
      }
      partial.duration = Math.max(0, performance.now() - turnStartMs);
    };

    const ensureStart = () => {
      if (!started) {
        started = true;
        stream.push({ type: "start", partial: snapshotPartial(partial) });
      }
    };

    const closeOpenBlock = () => {
      if (openKind === "thinking" && openIdx >= 0) {
        const blk = partial.content[openIdx];
        if (thinkingStartMs !== null) {
          blk.duration = Math.max(0, Math.round(performance.now() - thinkingStartMs));
          thinkingStartMs = null;
        }
        stream.push({
          type: "thinking_end",
          contentIndex: openIdx,
          content: blk.thinking,
          partial: snapshotPartial(partial),
        });
      } else if (openKind === "text" && openIdx >= 0) {
        const blk = partial.content[openIdx];
        stream.push({
          type: "text_end",
          contentIndex: openIdx,
          content: blk.text,
          partial: snapshotPartial(partial),
        });
      }
      openKind = null;
      openIdx = -1;
    };

    const onAbort = () => {
      bridge.notify("cancel_turn", { turnId });
    };

    const cleanup = () => {
      bridge.offTurn(turnId);
      if (deadlineTimer) {
        clearTimeout(deadlineTimer);
        deadlineTimer = null;
      }
      for (const sig of abortSignals) {
        try {
          sig.removeEventListener("abort", onAbort);
        } catch {}
      }
    };

    if (abortSignals.some((s) => s.aborted)) {
      queueMicrotask(() => {
        partial.stopReason = "aborted";
        partial.errorMessage = "Aborted";
        const snap = snapshotPartial(partial);
        stream.push({ type: "error", reason: "aborted", error: snap });
        stream.end(snap);
      });
      return stream;
    }

    for (const sig of abortSignals) {
      sig.addEventListener("abort", onAbort, { once: true });
    }

    const deadlineRemMs = resolveDeadlineMs(options.deadline);
    if (deadlineRemMs !== null) {
      if (deadlineRemMs === 0) {
        onAbort();
      } else {
        deadlineTimer = setTimeout(onAbort, deadlineRemMs);
      }
    }

    bridge.onTurn(turnId, (ev) => {
      if (finished) return;
      switch (ev.kind) {
        case "thinking_delta": {
          markFirstToken();
          ensureStart();
          if (openKind !== "thinking") {
            closeOpenBlock();
            openKind = "thinking";
            openIdx = partial.content.length;
            thinkingStartMs = performance.now();
            partial.content.push({ type: "thinking", thinking: "" });
            stream.push({
              type: "thinking_start",
              contentIndex: openIdx,
              partial: snapshotPartial(partial),
            });
          }
          partial.content[openIdx].thinking += ev.delta;
          stream.push({
            type: "thinking_delta",
            contentIndex: openIdx,
            delta: ev.delta,
            partial: snapshotPartial(partial),
          });
          break;
        }
        case "text_delta": {
          markFirstToken();
          ensureStart();
          if (openKind !== "text") {
            closeOpenBlock();
            openKind = "text";
            openIdx = partial.content.length;
            partial.content.push({ type: "text", text: "" });
            stream.push({
              type: "text_start",
              contentIndex: openIdx,
              partial: snapshotPartial(partial),
            });
          }
          partial.content[openIdx].text += ev.delta;
          stream.push({
            type: "text_delta",
            contentIndex: openIdx,
            delta: ev.delta,
            partial: snapshotPartial(partial),
          });
          break;
        }
        case "tool_call": {
          markFirstToken();
          ensureStart();
          closeOpenBlock();
          const idx = partial.content.length;
          const args = ev.arguments && typeof ev.arguments === "object" ? ev.arguments : {};
          const tc = { type: "toolCall", id: ev.id, name: ev.name, arguments: args };
          partial.content.push({ type: "toolCall", id: ev.id, name: ev.name, arguments: {} });
          stream.push({
            type: "toolcall_start",
            contentIndex: idx,
            partial: snapshotPartial(partial),
          });
          const serialized = JSON.stringify(args);
          partial.content[idx] = tc;
          stream.push({
            type: "toolcall_delta",
            contentIndex: idx,
            delta: serialized,
            partial: snapshotPartial(partial),
          });
          stream.push({
            type: "toolcall_end",
            contentIndex: idx,
            toolCall: tc,
            partial: snapshotPartial(partial),
          });
          break;
        }
        case "usage": {
          partial.usage = mapUsage(ev.usage);
          partial.duration = Math.max(0, performance.now() - turnStartMs);
          break;
        }
        case "done": {
          finished = true;
          const elapsed = Math.max(0, performance.now() - turnStartMs);
          partial.duration = elapsed;
          if (partial.ttft === undefined) {
            partial.ttft = elapsed;
          }
          ensureStart();
          closeOpenBlock();
          partial.usage = mapUsage(ev.usage);
          partial.stopReason = ev.stop_reason || "stop";
          const finalMsg = snapshotPartial(partial);
          stream.push({ type: "done", reason: finalMsg.stopReason, message: finalMsg });
          stream.end(finalMsg);
          cleanup();
          break;
        }
        case "error": {
          finished = true;
          partial.duration = Math.max(0, performance.now() - turnStartMs);
          ensureStart();
          closeOpenBlock();
          const reason = ev.aborted ? "aborted" : "error";
          partial.stopReason = reason;
          partial.errorMessage = ev.message || "Antigravity ACP error";
          const errMsg = snapshotPartial(partial);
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

    const hasExplicitSession = Boolean(options.sessionId);
    const sessionId = hasExplicitSession
      ? options.sessionId
      : `ephemeral_${Date.now()}_${turnCounter}`;
    if (hasExplicitSession) {
      activeSessionId = sessionId;
    }

    const rawTools = Array.isArray(context?.tools) ? context.tools : [];
    const rawSystemPrompt = context?.systemPrompt || null;

    // Delta cache for persistent sessions: skip re-serializing unchanged 1 MB tools / 75 KB prompt.
    let useCachedTools = false;
    let useCachedSystemPrompt = false;
    let toolsPayload = null;
    let systemPromptPayload = null;

    const toolsSig = buildToolsSignature(rawTools);
    const sysSig = buildSystemPromptSignature(rawSystemPrompt);

    if (hasExplicitSession) {
      const prev = sessionIpcCache.get(sessionId);
      if (prev && prev.toolsSig === toolsSig && prev.toolsRef === rawTools) {
        useCachedTools = true;
      } else {
        toolsPayload = rawTools.map((t) => ({
          name: t.name,
          description: t.description || "",
          parameters: t.parameters || { type: "object", properties: {} },
        }));
      }
      if (prev && prev.sysSig === sysSig) {
        useCachedSystemPrompt = true;
      } else {
        systemPromptPayload = rawSystemPrompt;
      }
      sessionIpcCache.set(sessionId, { toolsSig, toolsRef: rawTools, sysSig });
    } else {
      toolsPayload = rawTools.map((t) => ({
        name: t.name,
        description: t.description || "",
        parameters: t.parameters || { type: "object", properties: {} },
      }));
      systemPromptPayload = rawSystemPrompt;
    }

    const turnParams = {
      turnId,
      sessionId,
      modelId: model.id,
      reasoning: options.reasoning || null,
      disableReasoning: Boolean(options.disableReasoning || options.forceReasoningOff),
      cwd: resolvedCwd,
      systemPrompt: useCachedSystemPrompt ? null : systemPromptPayload,
      useCachedSystemPrompt,
      tools: useCachedTools ? null : toolsPayload,
      useCachedTools,
      toolChoice: options.toolChoice ?? null,
      ephemeral: !hasExplicitSession,
      messages: Array.isArray(context?.messages) ? context.messages : [],
    };

    if (typeof options.onPayload === "function") {
      try {
        options.onPayload(turnParams);
      } catch {}
    }

    bridge.request("start_turn", { params: turnParams }).catch((err) => {
      if (finished) return;
      finished = true;
      partial.stopReason = "error";
      partial.errorMessage = String(err?.message || err);
      const errMsg = snapshotPartial(partial);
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

  // Register cached models synchronously at t=0ms; if cache is absent, probe `init` and ALWAYS
  // fall back to default models rather than returning early (so `/agyrs` and tools always register).
  const cachedModels = loadCachedModelsSync();
  if (cachedModels && cachedModels.length > 0) {
    registerWithModels(cachedModels);
  } else {
    try {
      const initInfo = await bridge.request("init");
      const discovered = Array.isArray(initInfo?.models) && initInfo.models.length > 0
        ? initInfo.models
        : FALLBACK_MODELS.map(normalizeCachedModel);
      registerWithModels(discovered);
    } catch (err) {
      pi.logger?.warn?.(`[agyrs-omp] failed to start Rust bridge during init: ${err?.message || err}`);
      registerWithModels(FALLBACK_MODELS.map(normalizeCachedModel));
    }
  }

  // Register Nano Banana image generation tool (usable by ANY model in OMP)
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
      async execute(_toolCallId, params, signal, _onUpdate, ctx) {
        const cwd = ctx?.cwd || pi.cwd || process.cwd();
        const turnId = `img_${Date.now()}_${++turnCounter}`;
        const onAbort = () => bridge.notify("cancel_turn", { turnId });
        if (signal) {
          if (signal.aborted) {
            throw new Error("Image generation aborted");
          }
          signal.addEventListener("abort", onAbort, { once: true });
        }
        try {
          const res = await bridge.request("generate_image", {
            turnId,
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
        } finally {
          if (signal) {
            try {
              signal.removeEventListener("abort", onAbort);
            } catch {}
          }
        }
      },
    });
  }

  // Slash command: /agyrs <doctor|models|mode|image|update|login|logout>
  if (typeof pi.registerCommand === "function") {
    pi.registerCommand("agyrs", {
      description: "Manage Antigravity ACP Rust bridge (doctor|models|mode|image|update|login|logout)",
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
            const lines = [
              `agyrs-omp OK (${report.agentInfo?.name || "Antigravity ACP"} v${report.agentInfo?.version || "?"})`,
              `Tier: ${report.tierName || "unknown"} | Models: ${report.modelCount}`,
              `Mode: tool=${report.toolMode}, permission=${report.permissionMode}, skipPermissions=${report.dangerouslySkipPermissions}, isolated=${report.isolateGeminiDir} | Active sessions: ${report.activeSessions}`,
              `Nano Banana: available via ${report.nanoBanana?.via} (dispatcher: ${report.nanoBanana?.dispatcherModel})`,
            ];
            if (report.update?.updateAvailable && report.update?.latestVersion) {
              lines.push(
                `Update available: v${report.update.latestVersion} (current v${report.update.currentVersion}) — run /agyrs update`
              );
            }
            notify(lines.join("\n"));
          } else if (sub === "update") {
            const checkOnly = parts.includes("--check") || parts.includes("check");
            const force = parts.includes("--force") || parts.includes("force");
            if (checkOnly) {
              const res = await bridge.request("check_update", { force: true });
              if (res.updateAvailable && res.latestVersion) {
                notify(
                  `Update available: agyrs-omp v${res.latestVersion} (current v${res.currentVersion}). Run /agyrs update to install.`
                );
              } else {
                notify(`agyrs-omp is up to date (v${res.currentVersion}).`);
              }
            } else {
              notify("Checking and installing agyrs-omp update...");
              const res = await bridge.request("update", { force });
              notify(res.message || "Update completed.");
            }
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
            sessionIpcCache.clear();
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
              "Commands: /agyrs doctor | /agyrs models | /agyrs mode <bridged|native-acp> [yolo|auto-edit|default] | /agyrs image <prompt> | /agyrs update [--check|--force] | /agyrs login [method] | /agyrs logout"
            );
          }
        } catch (err) {
          notify(`[agyrs-omp] Error: ${err?.message || err}`);
        }
      },
    });
  }

  const closeTrackedSession = () => {
    if (activeSessionId) {
      sessionIpcCache.delete(activeSessionId);
      bridge.notify("close_session", { sessionId: activeSessionId });
      activeSessionId = null;
    }
  };

  let notifiedUpdate = false;
  // Track active UI context, pre-warm ACP when using Antigravity, and clean up sessions cleanly.
  if (typeof pi.on === "function") {
    pi.on("session_start", (_event, ctx) => {
      latestCtx = ctx || latestCtx;
      const activeProvider = ctx?.model?.provider || ctx?.session?.model?.provider;
      if (activeProvider === PROVIDER_ID) {
        bridge
          .request("warmup", { cwd: ctx?.cwd || pi.cwd || process.cwd() })
          .then((res) => {
            if (Array.isArray(res?.models) && res.models.length > 0) {
              registerWithModels(res.models);
            }
            if (
              !notifiedUpdate &&
              res?.update?.updateAvailable &&
              res?.update?.latestVersion &&
              ctx?.ui?.notify
            ) {
              notifiedUpdate = true;
              ctx.ui.notify(
                `agyrs-omp v${res.update.latestVersion} available (current v${res.update.currentVersion}) — run /agyrs update`
              );
            }
          })
          .catch(() => {});
      }
    });
    pi.on("agent_start", (_event, ctx) => {
      latestCtx = ctx || latestCtx;
    });
    pi.on("session_switch", () => {
      closeTrackedSession();
    });
    pi.on("session_compact", () => {
      closeTrackedSession();
    });
    pi.on("session_shutdown", async () => {
      closeTrackedSession();
      await bridge.shutdown();
    });
  }
}
