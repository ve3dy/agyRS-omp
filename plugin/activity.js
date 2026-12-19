import { defaultSessionStore, NOOP_TURN_ACTIVITY } from "./lifecycle.js";

export const TURN_ACTIVITY_WIDGET_KEY = "agyrs-acp-turn-activity";
export const TURN_ACTIVITY_SHOW_DELAY_MS = 4000;
export const TURN_ACTIVITY_ELAPSED_AFTER_MS = 15000;
export const IMAGE_PULSE_FRAMES = [
  { glyph: "○" },
  { glyph: "◎" },
  { glyph: "◉" },
  { glyph: "●" },
  { glyph: "◉" },
  { glyph: "◎" },
];
export const IMAGE_PULSE_INTERVAL_MS = 140;

export function mountPulsingWidget({
  ctx,
  key,
  hostTui = null,
  pulseIntervalMs = IMAGE_PULSE_INTERVAL_MS,
  plainIntervalMs = 0,
  buildSpans,
  buildPlainLines,
  isCurrent = () => true,
}) {
  if (!ctx || ctx.hasUI === false || typeof ctx.ui?.setWidget !== "function") {
    return null;
  }

  let mounted = true;
  let timer = null;
  let tick = null;

  const clearTimer = () => {
    clearInterval(timer);
    timer = null;
  };

  const renderPlain = () => {
    if (!mounted || !isCurrent()) return;
    try {
      ctx.ui.setWidget(key, buildPlainLines(), { placement: "aboveEditor" });
    } catch {}
  };

  if (hostTui?.tui?.jsx && hostTui?.tui?.signal) {
    tick = hostTui.tui.signal(0);
    timer = setInterval(() => {
      if (mounted && isCurrent()) tick.set(tick() + 1);
    }, pulseIntervalMs);
    timer.unref?.();

    try {
      ctx.ui.setWidget(
        key,
        () => {
          hostTui.tui.onCleanup?.(clearTimer);
          return hostTui.tui.jsx("text", {
            spans: () => buildSpans(tick()),
          });
        },
        { placement: "aboveEditor" }
      );
    } catch {
      mounted = false;
      clearTimer();
      return null;
    }
  } else {
    renderPlain();
    if (plainIntervalMs > 0) {
      timer = setInterval(renderPlain, plainIntervalMs);
      timer.unref?.();
    }
  }

  return {
    refresh() {
      if (!mounted || !isCurrent()) return;
      if (tick) {
        tick.set(tick() + 1);
      } else {
        renderPlain();
      }
    },
    unmount() {
      if (!mounted) return;
      mounted = false;
      clearTimer();
      if (isCurrent()) {
        try {
          ctx.ui.setWidget(key, undefined);
        } catch {}
      }
    },
  };
}

/**
 * Format elapsed milliseconds as a calm, compact human-readable duration:
 * - `< 60s` -> `45s`
 * - `>= 60s & < 3600s` -> `1m 35s` (or `2m` when seconds === 0)
 * - `>= 3600s` -> `1h 2m` (or `1h` when minutes === 0)
 */
export function formatElapsedDuration(ms) {
  if (typeof ms !== "number" || !Number.isFinite(ms) || ms <= 0) return "0s";
  const totalSecs = Math.floor(ms / 1000);
  if (totalSecs < 60) return `${totalSecs}s`;
  if (totalSecs < 3600) {
    const mins = Math.floor(totalSecs / 60);
    const secs = totalSecs % 60;
    return secs === 0 ? `${mins}m` : `${mins}m ${secs}s`;
  }
  const hours = Math.floor(totalSecs / 3600);
  const mins = Math.floor((totalSecs % 3600) / 60);
  return mins === 0 ? `${hours}h` : `${hours}h ${mins}m`;
}

function normalizeToolName(toolName) {
  if (typeof toolName !== "string") return null;
  const trimmed = toolName.trim();
  return trimmed || null;
}

function resolvePhaseBaseLabel(phase, toolName) {
  if (phase === "retrying") {
    return "Reconnecting";
  }
  if (phase === "post_stream") {
    const cleanTool = normalizeToolName(toolName);
    return cleanTool ? `Preparing ${cleanTool}` : "Preparing tool call";
  }
  return "Thinking";
}

function resolveActivityCopy({
  phase = "connecting",
  toolName = null,
  silentSinceMs,
  now = Date.now(),
  elapsedAfterMs = TURN_ACTIVITY_ELAPSED_AFTER_MS,
}) {
  const silentMs =
    typeof silentSinceMs === "number" && Number.isFinite(silentSinceMs)
      ? Math.max(0, now - silentSinceMs)
      : 0;
  const elapsedSecs = Math.floor(silentMs / 1000);
  const showElapsed = silentMs >= elapsedAfterMs && elapsedSecs > 0;
  const baseLabel = resolvePhaseBaseLabel(phase, toolName);
  return { baseLabel, silentMs, showElapsed };
}

export function buildTurnActivitySpans({
  frameIndex = 0,
  phase = "connecting",
  toolName = null,
  silentSinceMs,
  now = Date.now(),
  elapsedAfterMs = TURN_ACTIVITY_ELAPSED_AFTER_MS,
}) {
  const frame = IMAGE_PULSE_FRAMES[Math.abs(Math.floor(frameIndex)) % IMAGE_PULSE_FRAMES.length];
  const { baseLabel, silentMs, showElapsed } = resolveActivityCopy({
    phase,
    toolName,
    silentSinceMs,
    now,
    elapsedAfterMs,
  });

  if (showElapsed) {
    return [
      { t: frame.glyph, s: "dim" },
      { t: ` ${baseLabel}`, s: "muted" },
      { t: ` (${formatElapsedDuration(silentMs)})`, s: "dim" },
      { t: "…", s: "muted" },
    ];
  }
  return [
    { t: frame.glyph, s: "dim" },
    { t: ` ${baseLabel}…`, s: "muted" },
  ];
}

export function formatTurnActivityWorkingMessage(opts) {
  const { baseLabel, silentMs, showElapsed } = resolveActivityCopy(opts);
  const suffix = showElapsed ? ` (${formatElapsedDuration(silentMs)})` : "";
  return `${baseLabel}${suffix}…`;
}

export function startTurnActivityMonitor(
  ctx,
  {
    store = defaultSessionStore,
    hostTui = null,
    showDelayMs = TURN_ACTIVITY_SHOW_DELAY_MS,
    connectingDelayMs = showDelayMs,
    elapsedAfterMs = TURN_ACTIVITY_ELAPSED_AFTER_MS,
    pulseIntervalMs = IMAGE_PULSE_INTERVAL_MS,
  } = {}
) {
  const canSetWorking = Boolean(
    ctx && ctx.hasUI !== false && typeof ctx.ui?.setWorkingMessage === "function"
  );
  // Prefer OMP's single native working line; only fall back to a widget when unavailable.
  const canUseWidget =
    !canSetWorking &&
    Boolean(ctx && ctx.hasUI !== false && typeof ctx.ui?.setWidget === "function");
  if (!canUseWidget && !canSetWorking) {
    return NOOP_TURN_ACTIVITY;
  }

  const token = store.nextTurnActivityToken();
  let stopped = false;
  let visible = false;
  let didSetWorking = false;
  let lastWorkingText = null;
  let phase = "connecting";
  let toolName = null;
  let silentSinceMs = Date.now();
  let delayTimer = null;
  let workingTimer = null;
  let widgetHandle = null;

  const isCurrentToken = () => store.activeTurnActivityToken === token;

  const clearTimers = () => {
    clearTimeout(delayTimer);
    delayTimer = null;
    clearInterval(workingTimer);
    workingTimer = null;
  };

  const syncWorkingMessage = (now = Date.now()) => {
    if (!canSetWorking || !isCurrentToken()) return;
    const text = formatTurnActivityWorkingMessage({
      phase,
      toolName,
      silentSinceMs,
      now,
      elapsedAfterMs,
    });
    if (text === lastWorkingText) return;
    lastWorkingText = text;
    didSetWorking = true;
    try {
      ctx.ui.setWorkingMessage(text);
    } catch {}
  };

  const hide = () => {
    clearInterval(workingTimer);
    workingTimer = null;
    widgetHandle?.unmount();
    widgetHandle = null;
    visible = false;
    if (didSetWorking && canSetWorking && isCurrentToken()) {
      try {
        ctx.ui.setWorkingMessage();
      } catch {}
    }
    didSetWorking = false;
    lastWorkingText = null;
  };

  const show = () => {
    if (stopped || visible || !isCurrentToken()) return;
    visible = true;
    if (canSetWorking) {
      syncWorkingMessage();
      workingTimer = setInterval(() => {
        if (stopped || !visible) return;
        syncWorkingMessage();
      }, 1000);
      workingTimer.unref?.();
    } else if (canUseWidget) {
      widgetHandle = mountPulsingWidget({
        ctx,
        key: TURN_ACTIVITY_WIDGET_KEY,
        hostTui,
        pulseIntervalMs,
        plainIntervalMs: 1000,
        isCurrent: isCurrentToken,
        buildSpans: (frameIndex) =>
          buildTurnActivitySpans({
            frameIndex,
            phase,
            toolName,
            silentSinceMs,
            elapsedAfterMs,
          }),
        buildPlainLines: () => [
          `◉ ${formatTurnActivityWorkingMessage({
            phase,
            toolName,
            silentSinceMs,
            elapsedAfterMs,
          })}`,
        ],
      });
      if (!widgetHandle) {
        visible = false;
      }
    }
  };

  const armDelay = () => {
    clearTimeout(delayTimer);
    delayTimer = null;
    if (stopped) return;
    const delayMs = phase === "connecting" ? connectingDelayMs : showDelayMs;
    delayTimer = setTimeout(() => {
      delayTimer = null;
      show();
    }, Math.max(0, delayMs));
    delayTimer.unref?.();
  };

  armDelay();

  return {
    noteActivity(nextPhase, meta = null) {
      if (stopped) return;
      const prevPhase = phase;
      if (nextPhase) phase = nextPhase;
      const nextTool = normalizeToolName(meta?.toolName);
      silentSinceMs = Date.now();
      if (meta?.immediate) {
        if (nextTool) {
          toolName = nextTool;
        } else if (phase !== "post_stream" || prevPhase !== "post_stream") {
          toolName = null;
        }
        clearTimeout(delayTimer);
        delayTimer = null;
        if (visible) {
          if (canSetWorking) syncWorkingMessage();
          else widgetHandle?.refresh();
        } else {
          show();
        }
        return;
      }
      toolName = nextTool;
      hide();
      armDelay();
    },
    stop() {
      if (stopped) return;
      stopped = true;
      clearTimers();
      hide();
    },
  };
}
