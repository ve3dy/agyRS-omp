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
    name: "Gemini Neon",
    efforts: ["low", "medium", "high", "xhigh"],
    contextWindow: 1048576,
    maxTokens: 65536,
    reasoning: true,
    supportsImages: true,
  },
  {
    id: "gemini-4-carbon",
    name: "Gemini Carbon",
    efforts: ["low", "medium", "high"],
    contextWindow: 1048576,
    maxTokens: 65536,
    reasoning: true,
    supportsImages: true,
  },
  {
    id: "gemini-helium",
    name: "Gemini Helium",
    efforts: ["low", "medium", "high", "xhigh"],
    contextWindow: 1048576,
    maxTokens: 65536,
    reasoning: true,
    supportsImages: true,
  },
  {
    id: "gemini-4-hydrogen",
    name: "Gemini Hydrogen",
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

export function resolveStateDir(stateDirOverride) {
  return (
    stateDirOverride ||
    process.env.AGYRS_OMP_STATE_DIR ||
    path.join(os.homedir(), ".omp", "agent", "agyrs-omp")
  );
}

export function readConfigSync(stateDirOverride) {
  try {
    const raw = fs.readFileSync(path.join(resolveStateDir(stateDirOverride), "config.json"), "utf8");
    return JSON.parse(raw);
  } catch {
    return null;
  }
}

export function loadCachedModelsSync(stateDirOverride) {
  const cachePath = path.join(resolveStateDir(stateDirOverride), "models-cache.json");
  try {
    const raw = fs.readFileSync(cachePath, "utf8");
    const parsed = JSON.parse(raw);
    if (parsed?.schemaVersion === 1 && Array.isArray(parsed?.models) && parsed.models.length > 0) {
      return parsed.models.map(normalizeCachedModel);
    }
  } catch {}
  return null;
}

export function loadConfiguredAccountsSync(stateDirOverride) {
  const parsed = readConfigSync(stateDirOverride);
  const activeId = typeof parsed?.active_account === "string" ? parsed.active_account : "default";
  if (Array.isArray(parsed?.accounts) && parsed.accounts.length > 0) {
    return parsed.accounts
      .filter((a) => typeof a?.id === "string" && a.id.trim().length > 0)
      .map((a) => ({
        id: a.id.trim(),
        active: a.id.trim() === activeId,
        disabled: Boolean(a.disabled),
        email: typeof a.email === "string" && a.email ? a.email : null,
        tierName: typeof a.tier_name === "string" && a.tier_name ? a.tier_name : null,
        isolatedHome: a.isolated_home !== false,
      }));
  }
  return [{ id: "default", active: true, disabled: false, email: null, tierName: null, isolatedHome: false }];
}

export function loadModeSnapshotSync(stateDirOverride) {
  const parsed = readConfigSync(stateDirOverride);
  return {
    toolMode: typeof parsed?.tool_mode === "string" ? parsed.tool_mode : "bridged",
    permissionMode: typeof parsed?.permission_mode === "string" ? parsed.permission_mode : "yolo",
  };
}

function isExecutableFile(candidate) {
  try {
    if (!fs.statSync(candidate).isFile()) return false;
    fs.accessSync(candidate, fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

export function resolveSidecarBinary() {
  const exeName = process.platform === "win32" ? "agyrs-omp.exe" : "agyrs-omp";
  const envBin = process.env.AGYRS_OMP_BIN?.trim();
  if (envBin) {
    if (isExecutableFile(envBin)) {
      return envBin;
    }
    throw new Error(
      `AGYRS_OMP_BIN is set to '${envBin}', but the file does not exist or is not executable.`
    );
  }

  const stateDir = resolveStateDir();
  const candidates = [
    path.join(REPO_ROOT, "bin", exeName),
    path.join(REPO_ROOT, "target", "release", exeName),
    path.join(REPO_ROOT, "target", "debug", exeName),
    path.join(stateDir, "bin", exeName),
  ];

  for (const candidate of candidates) {
    if (isExecutableFile(candidate)) {
      return candidate;
    }
  }
  return exeName;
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

export class RustBridgeClient {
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

    child.on("close", (code, signal) => {
      if (this._proc !== child) return;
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
    return new Promise((resolve, reject) => {
      try {
        this._ensureRunning();
      } catch (err) {
        reject(err);
        return;
      }
      const reqId = this._nextReqId++;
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
    const child = this._proc;
    if (!child || child.exitCode !== null || child.killed) return;
    const shutdownReq = this.request("shutdown").catch(() => {});
    let timeoutId;
    try {
      await Promise.race([
        shutdownReq,
        new Promise((r) => {
          timeoutId = setTimeout(r, 1500);
          timeoutId.unref?.();
        }),
      ]);
    } finally {
      clearTimeout(timeoutId);
    }
    try {
      this._rl?.close();
      child.kill("SIGTERM");
    } catch {}
    if (this._proc === child) {
      this._proc = null;
    }
    this._failAll(new Error("Antigravity ACP bridge shut down"), child);
  }
}
