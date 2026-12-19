import { defaultSessionStore, NOOP_TURN_ACTIVITY } from "./lifecycle.js";

export const TURN_ACTIVITY_WIDGET_KEY = "agyrs-acp-turn-activity";
export const TURN_ACTIVITY_SHOW_DELAY_MS = 4000;
export const TURN_ACTIVITY_CONNECTING_DELAY_MS = 4000;
export const TURN_ACTIVITY_ELAPSED_AFTER_MS = 15000;
export const TURN_ACTIVITY_WARN_AFTER_MS = 90000;
export const IMAGE_PULSE_FRAMES = [
  { glyph: "○", tone: "dim" },
  { glyph: "◎", tone: "muted" },
  { glyph: "◉", tone: "accent" },
  { glyph: "●", tone: "accent" },
  { glyph: "◉", tone: "accent" },
  { glyph: "◎", tone: "muted" },
];
export const IMAGE_PULSE_INTERVAL_MS = 140;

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

function resolvePhaseBaseLabel(phase, toolName) {
  if (phase === "retrying") {
    return "Reconnecting";
  }
  if (phase === "post_stream") {
    const cleanTool = typeof toolName === "string" ? toolName.trim() : "";
    return cleanTool ? `Preparing ${cleanTool}` : "Preparing tool call";
  }
  return "Thinking";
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
  const silentMs =
    typeof silentSinceMs === "number" && Number.isFinite(silentSinceMs)
      ? Math.max(0, now - silentSinceMs)
      : 0;
  const elapsedSecs = Math.floor(silentMs / 1000);
  const showElapsed = silentMs >= elapsedAfterMs && elapsedSecs > 0;
  const baseLabel = resolvePhaseBaseLabel(phase, toolName);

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

export function formatTurnActivityWorkingMessage({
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
  const baseLabel = resolvePhaseBaseLabel(phase, toolName);
  const suffix =
    silentMs >= elapsedAfterMs && elapsedSecs > 0
      ? ` (${formatElapsedDuration(silentMs)})`
      : "";
  return `${baseLabel}${suffix}…`;
}

export function startTurnActivityMonitor(
  ctx,
  {
    store = defaultSessionStore,
    hostTui = null,
    showDelayMs = TURN_ACTIVITY_SHOW_DELAY_MS,
    connectingDelayMs = TURN_ACTIVITY_CONNECTING_DELAY_MS,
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
  let pulseTimer = null;

  const clearTimers = () => {
    clearTimeout(delayTimer);
    delayTimer = null;
    clearInterval(pulseTimer);
    pulseTimer = null;
  };

  const syncWorkingMessage = (now = Date.now()) => {
    if (!canSetWorking || store.activeTurnActivityToken !== token) return;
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
    clearInterval(pulseTimer);
    pulseTimer = null;
    if (visible && canUseWidget && store.activeTurnActivityToken === token) {
      try {
        ctx.ui.setWidget(TURN_ACTIVITY_WIDGET_KEY, undefined);
      } catch {}
    }
    visible = false;
    if (didSetWorking && canSetWorking && store.activeTurnActivityToken === token) {
      try {
        ctx.ui.setWorkingMessage();
      } catch {}
    }
    didSetWorking = false;
    lastWorkingText = null;
  };

  const show = () => {
    if (stopped || visible || store.activeTurnActivityToken !== token) return;
    visible = true;
    if (canSetWorking) {
      syncWorkingMessage();
      pulseTimer = setInterval(() => {
        if (stopped || !visible) return;
        syncWorkingMessage();
      }, 1000);
      pulseTimer.unref?.();
    } else if (canUseWidget) {
      if (hostTui?.tui?.jsx && hostTui?.tui?.signal) {
        const tick = hostTui.tui.signal(0);
        pulseTimer = setInterval(() => {
          if (stopped || !visible) return;
          tick.set(tick() + 1);
        }, pulseIntervalMs);
        pulseTimer.unref?.();

        try {
          ctx.ui.setWidget(
            TURN_ACTIVITY_WIDGET_KEY,
            () => {
              hostTui.tui.onCleanup?.(() => {
                clearInterval(pulseTimer);
                pulseTimer = null;
              });
              return hostTui.tui.jsx("text", {
                spans: () =>
                  buildTurnActivitySpans({
                    frameIndex: tick(),
                    phase,
                    toolName,
                    silentSinceMs,
                    elapsedAfterMs,
                  }),
              });
            },
            { placement: "aboveEditor" }
          );
        } catch {
          visible = false;
        }
      } else {
        const renderPlain = () => {
          const text = formatTurnActivityWorkingMessage({
            phase,
            toolName,
            silentSinceMs,
            elapsedAfterMs,
          });
          try {
            ctx.ui.setWidget(TURN_ACTIVITY_WIDGET_KEY, [`◉ ${text}`], {
              placement: "aboveEditor",
            });
          } catch {}
        };
        renderPlain();
        pulseTimer = setInterval(() => {
          if (stopped || !visible) return;
          renderPlain();
        }, 1000);
        pulseTimer.unref?.();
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
      if (nextPhase) phase = nextPhase;
      if (meta && typeof meta.toolName === "string" && meta.toolName.trim()) {
        toolName = meta.toolName.trim();
      } else {
        toolName = null;
      }
      silentSinceMs = Date.now();
      if (meta?.immediate) {
        clearTimeout(delayTimer);
        delayTimer = null;
        if (visible && canSetWorking) {
          syncWorkingMessage();
        } else if (!visible) {
          show();
        }
        return;
      }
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
