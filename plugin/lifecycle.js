export const NOOP_TURN_ACTIVITY = Object.freeze({ noteActivity() {}, stop() {} });

const DEFAULT_MAX_BLOB_CACHE_ENTRIES = 64;

/**
 * Per-extension-instance mutable state container.
 *
 * Keeps all session tracking, IPC delta caches, UI tokens, and inline image
 * blob caches scoped to a single extension instance instead of module globals.
 */
export class ExtensionSessionStore {
  constructor() {
    this.latestCtx = null;
    this.trackedSessionIds = new Set();
    this.subagentSessionIds = new Set();
    // Per-session IPC delta cache: avoids re-serializing unchanged 1 MB tool schemas every turn.
    this.sessionIpcCache = new Map();
    this.activeTurnActivity = NOOP_TURN_ACTIVITY;
    this.permissionQueue = Promise.resolve();
    this.inlineImageBlobCache = new Map();
    this.activeLoadingWidgetToken = 0;
    this.activeTurnActivityToken = 0;
    this.turnCounter = 0;
    this.registeredModels = [];
    this.notifiedUpdate = false;
  }

  nextTurnId(prefix = "t") {
    return `${prefix}_${Date.now()}_${++this.turnCounter}`;
  }

  nextLoadingWidgetToken() {
    return ++this.activeLoadingWidgetToken;
  }

  nextTurnActivityToken() {
    return ++this.activeTurnActivityToken;
  }

  stopActiveTurnActivity() {
    this.activeTurnActivity.stop();
    this.activeTurnActivity = NOOP_TURN_ACTIVITY;
  }

  resetOnBridgeReset() {
    this.stopActiveTurnActivity();
    this.sessionIpcCache.clear();
    this.trackedSessionIds.clear();
  }

  getBlobCache(key) {
    return this.inlineImageBlobCache.get(key);
  }

  setBoundedBlobCache(key, value, maxEntries = DEFAULT_MAX_BLOB_CACHE_ENTRIES) {
    if (!key) return;
    if (this.inlineImageBlobCache.size >= maxEntries && !this.inlineImageBlobCache.has(key)) {
      const oldest = this.inlineImageBlobCache.keys().next().value;
      if (oldest !== undefined) this.inlineImageBlobCache.delete(oldest);
    }
    this.inlineImageBlobCache.set(key, value);
  }
}

/** Fallback store used when standalone helpers are invoked directly (e.g. unit tests). */
export const defaultSessionStore = new ExtensionSessionStore();

export function isSubagentContext(ctx) {
  const agent = ctx?.agent;
  if (!agent || typeof agent !== "object") return false;
  if (typeof agent.kind === "string" && agent.kind !== "main") return true;
  if (typeof agent.depth === "number" && agent.depth > 0) return true;
  if (agent.parentId) return true;
  return false;
}

export function getContextSessionId(ctx) {
  try {
    const sid = ctx?.sessionManager?.getSessionId?.();
    if (typeof sid === "string" && sid.length > 0) return sid;
  } catch {}
  return null;
}

export function getContextAgentKey(ctx) {
  const id = ctx?.agent?.id;
  if (typeof id === "string" && id.length > 0) return id;
  return null;
}

/**
 * Create session lifecycle handlers shared across an extension instance.
 *
 * OMP reuses a single loaded extension instance (`preloadedExtensions`) across the main session
 * and all spawned subagents/advisors. When a parked subagent is later disposed, OMP emits
 * `session_shutdown` on that subagent's ExtensionRunner. Subagent lifecycle events must therefore
 * only close that subagent's own ACP session and must NEVER shut down the shared sidecar bridge
 * or close other active sessions.
 */
export function createSessionLifecycleHandlers({
  bridge,
  store = null,
  trackedSessionIds = store?.trackedSessionIds,
  sessionIpcCache = store?.sessionIpcCache,
  subagentSessionIds = store?.subagentSessionIds || new Set(),
  getLatestCtx = store ? () => store.latestCtx : () => null,
  setLatestCtx = store
    ? (ctx) => {
        store.latestCtx = ctx;
      }
    : () => {},
  defaultCwd,
  onWarmupResult,
  onForegroundStop = store ? () => store.stopActiveTurnActivity() : undefined,
  providerId = "antigravity-acp",
}) {
  const activeMainAgents = new Set();
  const agentSessionIds = new Map();

  const closeTrackedSession = (sessionId) => {
    if (!sessionId) return;
    sessionIpcCache.delete(sessionId);
    if (trackedSessionIds.delete(sessionId)) {
      bridge.notify("close_session", { sessionId });
    }
  };

  const closeTrackedSessions = () => {
    for (const sid of trackedSessionIds) {
      sessionIpcCache.delete(sid);
      bridge.notify("close_session", { sessionId: sid });
    }
    trackedSessionIds.clear();
    sessionIpcCache.clear();
  };

  return {
    onSessionStart(_event, ctx) {
      const agentKey = getContextAgentKey(ctx);
      const sid = getContextSessionId(ctx);
      if (agentKey && sid) {
        agentSessionIds.set(agentKey, sid);
      }
      if (isSubagentContext(ctx)) {
        if (sid) subagentSessionIds.add(sid);
        return;
      }
      if (sid) subagentSessionIds.delete(sid);
      if (ctx) {
        setLatestCtx(ctx);
      }
      if (agentKey) {
        activeMainAgents.add(agentKey);
      }
      const activeProvider = ctx?.model?.provider || ctx?.session?.model?.provider;
      if (activeProvider === providerId) {
        bridge
          .request("warmup", { cwd: ctx?.cwd || defaultCwd() })
          .then((res) => {
            if (onWarmupResult) onWarmupResult(res, ctx);
          })
          .catch(() => {});
      }
    },

    onAgentStart(_event, ctx) {
      const agentKey = getContextAgentKey(ctx);
      const sid = getContextSessionId(ctx);
      if (agentKey && sid) {
        agentSessionIds.set(agentKey, sid);
      }
      if (isSubagentContext(ctx)) {
        if (sid) subagentSessionIds.add(sid);
        return;
      }
      if (sid) subagentSessionIds.delete(sid);
      if (ctx) {
        setLatestCtx(ctx);
      }
      if (agentKey) {
        activeMainAgents.add(agentKey);
      }
    },

    onSessionSwitch(_event, ctx) {
      const agentKey = getContextAgentKey(ctx);
      const prevSid = agentKey ? agentSessionIds.get(agentKey) : null;
      const currSid = getContextSessionId(ctx);
      if (isSubagentContext(ctx)) {
        if (prevSid) {
          subagentSessionIds.delete(prevSid);
          closeTrackedSession(prevSid);
        }
        if (currSid) subagentSessionIds.add(currSid);
        if (agentKey) {
          if (currSid) agentSessionIds.set(agentKey, currSid);
          else agentSessionIds.delete(agentKey);
        }
        return;
      }
      if (onForegroundStop) onForegroundStop();
      if (prevSid || currSid) {
        if (prevSid) closeTrackedSession(prevSid);
        if (agentKey) {
          if (currSid) agentSessionIds.set(agentKey, currSid);
          else agentSessionIds.delete(agentKey);
        }
        return;
      }
      closeTrackedSessions();
    },

    onSessionCompact(_event, ctx) {
      const agentKey = getContextAgentKey(ctx);
      const prevSid = agentKey ? agentSessionIds.get(agentKey) : null;
      const currSid = getContextSessionId(ctx);
      if (isSubagentContext(ctx)) {
        if (currSid) closeTrackedSession(currSid);
        if (prevSid && prevSid !== currSid) closeTrackedSession(prevSid);
        if (agentKey && currSid) agentSessionIds.set(agentKey, currSid);
        return;
      }
      if (currSid || prevSid) {
        if (currSid) closeTrackedSession(currSid);
        if (prevSid && prevSid !== currSid) closeTrackedSession(prevSid);
        if (agentKey && currSid) agentSessionIds.set(agentKey, currSid);
        return;
      }
      closeTrackedSessions();
    },

    async onSessionShutdown(_event, ctx) {
      const agentKey = getContextAgentKey(ctx);
      const prevSid = agentKey ? agentSessionIds.get(agentKey) : null;
      const currSid = getContextSessionId(ctx);
      if (isSubagentContext(ctx)) {
        if (currSid) {
          subagentSessionIds.delete(currSid);
          closeTrackedSession(currSid);
        }
        if (prevSid && prevSid !== currSid) {
          subagentSessionIds.delete(prevSid);
          closeTrackedSession(prevSid);
        }
        if (agentKey) agentSessionIds.delete(agentKey);
        return;
      }
      if (onForegroundStop) onForegroundStop();
      if (agentKey) {
        activeMainAgents.delete(agentKey);
        agentSessionIds.delete(agentKey);
      }
      const currentLatest = getLatestCtx();
      const latestMatchesShuttingDown =
        currentLatest === ctx ||
        (agentKey !== null && getContextAgentKey(currentLatest) === agentKey);
      if (activeMainAgents.size > 0) {
        if (currSid) closeTrackedSession(currSid);
        if (prevSid && prevSid !== currSid) closeTrackedSession(prevSid);
        if (latestMatchesShuttingDown) setLatestCtx(null);
        return;
      }
      setLatestCtx(null);
      closeTrackedSessions();
      await bridge.shutdown();
    },
  };
}
