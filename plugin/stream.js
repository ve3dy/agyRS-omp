import crypto from "node:crypto";
import { AssistantEventStream } from "./bridge.js";
import { startTurnActivityMonitor } from "./activity.js";
import { getContextSessionId, NOOP_TURN_ACTIVITY } from "./lifecycle.js";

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

/**
 * Snapshot a partial assistant message so queued stream events are never mutated retroactively.
 *
 * When `openIdx` is provided:
 * - `openIdx >= 0`: O(1) object clone — shallow-copies only the currently mutating block
 *   at `openIdx` and the outer `content` array, structurally sharing all closed immutable blocks.
 * - `openIdx === -1`: no block is currently mutating; shallow-copies the outer `content` array only.
 * - `openIdx === undefined` (standalone callers): shallow-clones each block conservatively.
 */
export function snapshotPartial(partial, openIdx) {
  let content;
  if (openIdx === undefined) {
    content = partial.content.map((blk) =>
      blk.type === "toolCall"
        ? { ...blk, arguments: blk.arguments }
        : { ...blk }
    );
  } else if (openIdx >= 0 && openIdx < partial.content.length) {
    content = partial.content.slice();
    const blk = content[openIdx];
    content[openIdx] =
      blk.type === "toolCall"
        ? { ...blk, arguments: blk.arguments }
        : { ...blk };
  } else {
    content = partial.content.slice();
  }
  return {
    ...partial,
    usage: { ...partial.usage, cost: { ...partial.usage.cost } },
    content,
  };
}

function updateCanonicalHash(hash, value) {
  if (value === null) {
    hash.update("null");
    return;
  }
  const t = typeof value;
  if (t === "string") {
    hash.update(JSON.stringify(value));
    return;
  }
  if (t === "number") {
    hash.update(Number.isFinite(value) ? String(value) : "null");
    return;
  }
  if (t === "boolean") {
    hash.update(value ? "true" : "false");
    return;
  }
  if (Array.isArray(value)) {
    hash.update("[");
    for (let i = 0; i < value.length; i++) {
      if (i > 0) hash.update(",");
      updateCanonicalHash(hash, value[i]);
    }
    hash.update("]");
    return;
  }
  if (t === "object") {
    hash.update("{");
    const keys = Object.keys(value).sort();
    let first = true;
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i];
      const v = value[k];
      if (v === undefined) continue;
      if (!first) hash.update(",");
      first = false;
      hash.update(JSON.stringify(k));
      hash.update(":");
      updateCanonicalHash(hash, v);
    }
    hash.update("}");
    return;
  }
  hash.update("undefined");
}

/**
 * Deterministic parameter-aware structural signature for `context.tools`
 * so schema changes never hit a stale IPC cache, matching Rust's `fingerprint_tools`.
 */
export function buildToolsSignature(tools) {
  if (!Array.isArray(tools) || tools.length === 0) return "0";
  const hash = crypto.createHash("sha256");
  hash.update(`${tools.length}:`);
  for (let i = 0; i < tools.length; i++) {
    const t = tools[i] || {};
    hash.update(String(t.name || ""));
    hash.update("\0");
    hash.update(typeof t.description === "string" ? t.description : "");
    hash.update("\0");
    updateCanonicalHash(hash, t.parameters ?? null);
    hash.update("\n");
  }
  return `${tools.length}:${hash.digest("hex")}`;
}

export function buildSystemPromptSignature(sp) {
  if (!sp) return "";
  if (typeof sp === "string") {
    return `s:${sp.length}:${crypto.createHash("sha256").update(sp).digest("hex")}`;
  }
  try {
    const raw = JSON.stringify(sp);
    return `j:${raw.length}:${crypto.createHash("sha256").update(raw).digest("hex")}`;
  } catch {
    const fallback = String(sp);
    return `f:${fallback.length}:${crypto.createHash("sha256").update(fallback).digest("hex")}`;
  }
}

/**
 * Frame-paced micro-chunk smoother for coarse upstream ACP SSE deltas (`thinking` and `text`).
 *
 * - Emits the first slice synchronously when starting from idle so TTFT is never delayed.
 * - Drains remaining backlog on a ~16ms cadence with adaptive chunk sizing proportional to
 *   backlog so output glides smoothly without falling behind.
 * - Never splits UTF-16 surrogate pairs.
 * - `flush()` synchronously drains all buffered text immediately before block switches,
 *   `tool_call`, `done`, or `error`, adding 0ms extra total turn latency.
 */
export class LiveStreamPacer {
  constructor({
    onEmit,
    paceIntervalMs = 16,
    enabled = true,
    minChunkChars = 6,
    targetDrainTicks = 6,
  }) {
    this._onEmit = onEmit;
    this._paceIntervalMs = Math.max(1, Number(paceIntervalMs) || 16);
    this._enabled = Boolean(enabled);
    this._minChunkChars = Math.max(1, Number(minChunkChars) || 6);
    this._targetDrainTicks = Math.max(1, Number(targetDrainTicks) || 6);
    this._kind = null; // "thinking" | "text" | null
    this._buffer = "";
    this._timer = null;
  }

  get pendingLength() {
    return this._buffer.length;
  }

  push(kind, delta) {
    if (!delta) return;
    if (!this._enabled) {
      this._onEmit(kind, delta);
      return;
    }
    if (this._kind !== null && this._kind !== kind) {
      this.flush();
    }
    this._kind = kind;

    if (this._buffer.length === 0 && delta.length <= this._minChunkChars) {
      this._onEmit(kind, delta);
      return;
    }

    const wasEmpty = this._buffer.length === 0;
    this._buffer += delta;

    if (wasEmpty) {
      this._emitSlice();
    }
    if (this._buffer.length > 0 && this._timer === null) {
      this._startTimer();
    }
  }

  _computeSliceLength() {
    const len = this._buffer.length;
    if (len <= this._minChunkChars) return len;
    let take = Math.max(this._minChunkChars, Math.ceil(len / this._targetDrainTicks));
    if (take >= len) return len;

    const maxLookahead = Math.min(len, take + 4);
    for (let i = take; i < maxLookahead; i++) {
      const ch = this._buffer.charCodeAt(i);
      if (ch === 0x20 || ch === 0x0a || ch === 0x09) {
        take = i + 1;
        break;
      }
    }
    if (take < len) {
      const lastCode = this._buffer.charCodeAt(take - 1);
      if (lastCode >= 0xd800 && lastCode <= 0xdbff) {
        take += 1;
      }
    }
    return Math.min(take, len);
  }

  _emitSlice() {
    if (this._buffer.length === 0 || this._kind === null) {
      this._stopTimer();
      return;
    }
    const take = this._computeSliceLength();
    const chunk = this._buffer.slice(0, take);
    this._buffer = this._buffer.slice(take);
    const kind = this._kind;
    if (this._buffer.length === 0) {
      this._stopTimer();
    }
    this._onEmit(kind, chunk);
  }

  _startTimer() {
    if (this._timer !== null) return;
    this._timer = setInterval(() => {
      this._emitSlice();
    }, this._paceIntervalMs);
    this._timer.unref?.();
  }

  _stopTimer() {
    clearInterval(this._timer);
    this._timer = null;
  }

  flush() {
    this._stopTimer();
    if (this._buffer.length === 0 || this._kind === null) return;
    const kind = this._kind;
    const rest = this._buffer;
    this._buffer = "";
    this._onEmit(kind, rest);
  }

  dispose() {
    this._stopTimer();
    this._buffer = "";
    this._kind = null;
  }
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

export function createStreamSimple({ bridge, store, pi, hostTui, pacerOptions = {} }) {
  return function streamSimple(model, context, options = {}) {
    const stream = new AssistantEventStream();
    const turnId = store.nextTurnId("t");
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
        stream.push({ type: "start", partial: snapshotPartial(partial, -1) });
      }
    };

    const closeOpenBlock = () => {
      if (openKind === "thinking" && openIdx >= 0) {
        const blk = partial.content[openIdx];
        if (thinkingStartMs !== null) {
          blk.duration = Math.max(0, Math.round(performance.now() - thinkingStartMs));
          thinkingStartMs = null;
        }
        const closedIdx = openIdx;
        openKind = null;
        openIdx = -1;
        stream.push({
          type: "thinking_end",
          contentIndex: closedIdx,
          content: blk.thinking,
          partial: snapshotPartial(partial, -1),
        });
      } else if (openKind === "text" && openIdx >= 0) {
        const blk = partial.content[openIdx];
        const closedIdx = openIdx;
        openKind = null;
        openIdx = -1;
        stream.push({
          type: "text_end",
          contentIndex: closedIdx,
          content: blk.text,
          partial: snapshotPartial(partial, -1),
        });
      } else {
        openKind = null;
        openIdx = -1;
      }
    };

    const emitContentDelta = (kind, delta) => {
      if (finished || !delta) return;
      markFirstToken();
      ensureStart();
      if (kind === "thinking") {
        if (openKind !== "thinking") {
          closeOpenBlock();
          openKind = "thinking";
          openIdx = partial.content.length;
          thinkingStartMs = performance.now();
          partial.content.push({ type: "thinking", thinking: "" });
          stream.push({
            type: "thinking_start",
            contentIndex: openIdx,
            partial: snapshotPartial(partial, openIdx),
          });
        }
        partial.content[openIdx].thinking += delta;
        stream.push({
          type: "thinking_delta",
          contentIndex: openIdx,
          delta,
          partial: snapshotPartial(partial, openIdx),
        });
      } else {
        if (openKind !== "text") {
          closeOpenBlock();
          openKind = "text";
          openIdx = partial.content.length;
          partial.content.push({ type: "text", text: "" });
          stream.push({
            type: "text_start",
            contentIndex: openIdx,
            partial: snapshotPartial(partial, openIdx),
          });
        }
        partial.content[openIdx].text += delta;
        stream.push({
          type: "text_delta",
          contentIndex: openIdx,
          delta,
          partial: snapshotPartial(partial, openIdx),
        });
      }
    };

    const pacer = new LiveStreamPacer({
      ...pacerOptions,
      ...(options.paceIntervalMs !== undefined ? { paceIntervalMs: options.paceIntervalMs } : {}),
      ...(options.paceEnabled !== undefined ? { enabled: options.paceEnabled } : {}),
      onEmit: emitContentDelta,
    });

    const onAbort = () => {
      bridge.notify("cancel_turn", { turnId });
    };

    let turnActivity = NOOP_TURN_ACTIVITY;

    const cleanup = () => {
      pacer.dispose();
      turnActivity.stop();
      if (store.activeTurnActivity === turnActivity) {
        store.activeTurnActivity = NOOP_TURN_ACTIVITY;
      }
      turnActivity = NOOP_TURN_ACTIVITY;
      bridge.offTurn(turnId);
      clearTimeout(deadlineTimer);
      deadlineTimer = null;
      for (const sig of abortSignals) {
        try {
          sig.removeEventListener("abort", onAbort);
        } catch {}
      }
    };

    const deadlineRemMs = resolveDeadlineMs(options.deadline);
    if (abortSignals.some((s) => s.aborted) || deadlineRemMs === 0) {
      queueMicrotask(() => {
        partial.stopReason = "aborted";
        partial.errorMessage = deadlineRemMs === 0 ? "Deadline exceeded" : "Aborted";
        const snap = snapshotPartial(partial, -1);
        stream.push({ type: "error", reason: "aborted", error: snap });
        stream.end(snap);
      });
      return stream;
    }

    const hasExplicitSession = Boolean(options.sessionId);
    const sessionId = hasExplicitSession
      ? options.sessionId
      : store.nextTurnId("ephemeral");
    if (hasExplicitSession) {
      store.trackedSessionIds.add(sessionId);
    }

    const mainSid = getContextSessionId(store.latestCtx);
    const isForegroundTurn = Boolean(
      hasExplicitSession &&
        store.latestCtx &&
        store.latestCtx.hasUI !== false &&
        !store.subagentSessionIds.has(sessionId) &&
        (!mainSid || sessionId === mainSid)
    );
    if (isForegroundTurn) {
      store.stopActiveTurnActivity();
      turnActivity = startTurnActivityMonitor(store.latestCtx, { store, hostTui });
      store.activeTurnActivity = turnActivity;
    }

    for (const sig of abortSignals) {
      sig.addEventListener("abort", onAbort, { once: true });
    }

    if (deadlineRemMs !== null && deadlineRemMs > 0) {
      deadlineTimer = setTimeout(onAbort, deadlineRemMs);
    }

    bridge.onTurn(turnId, (ev) => {
      if (finished) return;
      switch (ev.kind) {
        case "thinking_delta": {
          turnActivity.noteActivity("post_stream");
          pacer.push("thinking", ev.delta);
          break;
        }
        case "text_delta": {
          turnActivity.noteActivity("post_stream");
          pacer.push("text", ev.delta);
          break;
        }
        case "turn_progress": {
          if (ev.phase === "retrying") {
            turnActivity.noteActivity("retrying", { immediate: true });
          } else if (ev.phase === "tool_call") {
            turnActivity.noteActivity("post_stream", {
              toolName:
                typeof ev.tool_name === "string" && ev.tool_name.trim()
                  ? ev.tool_name.trim()
                  : null,
              immediate: true,
            });
          } else {
            turnActivity.noteActivity("post_stream");
          }
          break;
        }
        case "tool_call": {
          // Flush any paced thinking/text immediately so ordering is 100% preserved with 0ms lag.
          pacer.flush();
          // ACP delivers buffered tool calls once complete (not streamed token-by-token).
          // Do not mark TTFT at completion time and do not emit a synthetic single-tick
          // `toolcall_delta` containing the entire serialized payload (which spikes live tok/s).
          turnActivity.noteActivity("post_stream");
          partial.duration = Math.max(0, performance.now() - turnStartMs);
          ensureStart();
          closeOpenBlock();
          const idx = partial.content.length;
          const args = ev.arguments && typeof ev.arguments === "object" ? ev.arguments : {};
          const tc = { type: "toolCall", id: ev.id, name: ev.name, arguments: args };
          partial.content.push({ type: "toolCall", id: ev.id, name: ev.name, arguments: {} });
          stream.push({
            type: "toolcall_start",
            contentIndex: idx,
            partial: snapshotPartial(partial, -1),
          });
          partial.content[idx] = tc;
          stream.push({
            type: "toolcall_end",
            contentIndex: idx,
            toolCall: tc,
            partial: snapshotPartial(partial, -1),
          });
          break;
        }
        case "usage": {
          partial.usage = mapUsage(ev.usage);
          partial.duration = Math.max(0, performance.now() - turnStartMs);
          break;
        }
        case "done": {
          pacer.flush();
          finished = true;
          const elapsed = Math.max(0, performance.now() - turnStartMs);
          partial.duration = elapsed;
          // Only fall back to `ttft = elapsed` for empty turns; for buffered tool-only turns
          // leave `ttft` unset so OMP computes `usage.output / duration` instead of dividing by ~0ms.
          if (partial.ttft === undefined && partial.content.length === 0) {
            partial.ttft = elapsed;
          }
          ensureStart();
          closeOpenBlock();
          partial.usage = mapUsage(ev.usage);
          partial.stopReason = ev.stop_reason || "stop";
          const finalMsg = snapshotPartial(partial, -1);
          stream.push({ type: "done", reason: finalMsg.stopReason, message: finalMsg });
          stream.end(finalMsg);
          cleanup();
          if (!hasExplicitSession && finalMsg.stopReason !== "toolUse") {
            bridge.notify("close_session", { sessionId });
          }
          break;
        }
        case "error": {
          pacer.flush();
          finished = true;
          partial.duration = Math.max(0, performance.now() - turnStartMs);
          ensureStart();
          closeOpenBlock();
          const reason = ev.aborted ? "aborted" : "error";
          partial.stopReason = reason;
          partial.errorMessage = ev.message || "Antigravity ACP error";
          const errMsg = snapshotPartial(partial, -1);
          stream.push({ type: "error", reason, error: errMsg });
          stream.end(errMsg);
          cleanup();
          if (!hasExplicitSession) {
            bridge.notify("close_session", { sessionId });
          }
          break;
        }
      }
    });

    const resolvedCwd =
      options.cwd ||
      (typeof options.getCwd === "function" ? options.getCwd() : null) ||
      pi.cwd ||
      process.cwd();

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
      const prev = store.sessionIpcCache.get(sessionId);
      if (prev && prev.toolsSig === toolsSig) {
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

    bridge
      .request("start_turn", { params: turnParams })
      .then(() => {
        if (hasExplicitSession) {
          store.sessionIpcCache.set(sessionId, { toolsSig, sysSig });
        }
      })
      .catch((err) => {
        if (finished) return;
        pacer.flush();
        finished = true;
        partial.stopReason = "error";
        partial.errorMessage = String(err?.message || err);
        const errMsg = snapshotPartial(partial, -1);
        stream.push({ type: "error", reason: "error", error: errMsg });
        stream.end(errMsg);
        cleanup();
        if (!hasExplicitSession) {
          bridge.notify("close_session", { sessionId });
        }
      });

    return stream;
  };
}
