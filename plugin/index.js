import { spawn } from "node:child_process";
import crypto from "node:crypto";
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

export function loadCachedModelsSync(stateDirOverride) {
  const stateDir =
    stateDirOverride ||
    process.env.AGYRS_OMP_STATE_DIR ||
    path.join(os.homedir(), ".omp", "agent", "agyrs-omp");
  const cachePath = path.join(stateDir, "models-cache.json");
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
  const stateDir =
    stateDirOverride ||
    process.env.AGYRS_OMP_STATE_DIR ||
    path.join(os.homedir(), ".omp", "agent", "agyrs-omp");
  const configPath = path.join(stateDir, "config.json");
  try {
    const raw = fs.readFileSync(configPath, "utf8");
    const parsed = JSON.parse(raw);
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
  } catch {}
  return [{ id: "default", active: true, disabled: false, email: null, tierName: null, isolatedHome: false }];
}

const AGYRS_SUBCOMMANDS = [
  { name: "doctor", description: "Check ACP status, active account, models, and updates" },
  { name: "login", description: "Add a new account or sign in (picker or /agyrs login <name>)" },
  { name: "logout", description: "Sign out or remove an account (picker or /agyrs logout <name>)" },
  { name: "account", description: "Switch, list, enable/disable accounts, or configure failover" },
  { name: "models", description: "Refresh available Antigravity ACP models" },
  { name: "mode", description: "Set tool mode (bridged|native-acp) and permission mode" },
  { name: "image", description: "Generate an image with Antigravity Nano Banana" },
  { name: "update", description: "Check for or install agyrs-omp updates" },
];

const AGYRS_ACCOUNT_ACTIONS = [
  { name: "list", description: "List configured accounts and status" },
  { name: "add", description: "Create a new isolated Antigravity account" },
  { name: "use", description: "Switch active Antigravity account" },
  { name: "login", description: "Sign in or re-authenticate an account" },
  { name: "logout", description: "Sign out of an account" },
  { name: "remove", description: "Remove an isolated account" },
  { name: "usage", description: "Check Antigravity quota usage" },
  { name: "enable", description: "Re-enable a disabled account" },
  { name: "disable", description: "Disable an account (excluded from failover)" },
  { name: "failover", description: "Configure automatic failover and cooldown" },
];

const AGYRS_TOOL_MODES = [
  { name: "bridged", description: "Bridge OMP tools via loopback MCP (default)" },
  { name: "native-acp", description: "Let agy acp run its own built-in tools" },
];

const AGYRS_PERMISSION_MODES = [
  { name: "yolo", description: "Auto-approve all tool permission requests (default)" },
  { name: "auto-edit", description: "Auto-approve reads & edits; ask for shell/destructive tools" },
  { name: "default", description: "Ask before approving native ACP tools" },
];

const AGYRS_LOGIN_METHODS = [
  { name: "oauth-personal", description: "Interactive Google OAuth sign-in (default)" },
  { name: "gemini-api-key", description: "Authenticate with a Gemini API key" },
  { name: "agent-platform", description: "Authenticate via Google Agent Platform" },
];

const KNOWN_LOGIN_METHODS = new Set(AGYRS_LOGIN_METHODS.map((m) => m.name));

const AGYRS_UPDATE_FLAGS = [
  { name: "--check", description: "Check for updates without installing" },
  { name: "--force", description: "Force reinstall even if already on the latest version" },
];

const AGYRS_FAILOVER_MODES = [
  { name: "on", description: "Enable automatic account failover" },
  { name: "off", description: "Disable automatic account failover" },
];

const AGYRS_FAILOVER_COOLDOWNS = [
  { name: "60", description: "1 minute cooldown" },
  { name: "180", description: "3 minutes cooldown" },
  { name: "300", description: "5 minutes cooldown (default)" },
  { name: "600", description: "10 minutes cooldown" },
];

function formatAccountCompletionDescription(acct) {
  const parts = [];
  if (acct.email) parts.push(acct.email);
  const tags = [];
  if (acct.active) tags.push("active");
  if (acct.disabled) tags.push("disabled");
  if (acct.tierName) tags.push(acct.tierName);
  if (!acct.isolatedHome) tags.push("system");
  if (tags.length > 0) parts.push(`[${tags.join(", ")}]`);
  return parts.join(" ");
}

function buildCompletionItems(candidates, needle, prefixBase) {
  const lowerNeedle = needle.toLowerCase();
  const base = prefixBase ? `${prefixBase} ` : "";
  const items = candidates
    .filter((c) => c.name.toLowerCase().startsWith(lowerNeedle))
    .map((c) => ({
      value: `${base}${c.name}`,
      label: c.name,
      ...(c.description ? { description: c.description } : {}),
    }));
  return items.length > 0 ? items : null;
}

/**
 * Pure argument completer for OMP's `/agyrs` slash command.
 * Receives the substring after `/agyrs ` and returns `AutocompleteItem[] | null`.
 */
export function getAgyrsArgumentCompletions(prefix, options = {}) {
  const raw = typeof prefix === "string" ? prefix : "";
  const endsWithSpace = /\s$/.test(raw);
  const trimmed = raw.trim();
  const parts = trimmed ? trimmed.split(/\s+/) : [];

  const priorTokens = endsWithSpace ? parts : parts.slice(0, -1);
  const current = endsWithSpace ? "" : parts[parts.length - 1] || "";

  // Position 0: top-level subcommand
  if (priorTokens.length === 0) {
    return buildCompletionItems(AGYRS_SUBCOMMANDS, current, "");
  }

  const subRaw = priorTokens[0];
  const sub = subRaw.toLowerCase();
  const basePrefix = priorTokens.join(" ");

  const getAccounts = () => {
    const loader = typeof options.getAccounts === "function" ? options.getAccounts : loadConfiguredAccountsSync;
    const list = loader();
    return Array.isArray(list) ? list : [];
  };

  const accountCandidates = (filterFn = () => true) =>
    getAccounts()
      .filter(filterFn)
      .map((a) => ({
        name: a.id,
        description: formatAccountCompletionDescription(a),
      }));

  if (sub === "account" || sub === "accounts" || sub === "acc") {
    if (priorTokens.length === 1) {
      return buildCompletionItems(AGYRS_ACCOUNT_ACTIONS, current, basePrefix);
    }

    const action = priorTokens[1].toLowerCase();

    if (action === "list" || action === "ls" || action === "status") {
      const used = new Set(priorTokens.slice(2).map((t) => t.toLowerCase()));
      if (used.has("--usage") || used.has("usage")) return null;
      return buildCompletionItems(
        [{ name: "--usage", description: "Include live quota usage for each account" }],
        current,
        basePrefix
      );
    }

    if (action === "add") {
      // Position 2 is a new user-chosen account name.
      if (priorTokens.length === 2) return null;
      const extra = priorTokens.slice(3).map((t) => t.toLowerCase());
      if (extra.includes("--no-login")) return null;
      const hasMethod = extra.some((t) => !t.startsWith("-"));
      if (hasMethod) return null;
      const candidates = [
        { name: "--no-login", description: "Create account without launching sign-in" },
        ...AGYRS_LOGIN_METHODS,
      ];
      return buildCompletionItems(candidates, current, basePrefix);
    }

    if (action === "use" || action === "switch") {
      if (priorTokens.length !== 2) return null;
      return buildCompletionItems(accountCandidates((a) => !a.disabled), current, basePrefix);
    }

    if (action === "login") {
      if (priorTokens.length === 2) {
        return buildCompletionItems(accountCandidates((a) => !a.disabled), current, basePrefix);
      }
      if (priorTokens.length === 3) {
        return buildCompletionItems(AGYRS_LOGIN_METHODS, current, basePrefix);
      }
      return null;
    }

    if (action === "logout" || action === "usage") {
      if (priorTokens.length !== 2) return null;
      return buildCompletionItems(accountCandidates(() => true), current, basePrefix);
    }

    if (action === "remove" || action === "rm" || action === "delete") {
      if (priorTokens.length !== 2) return null;
      return buildCompletionItems(accountCandidates((a) => a.id !== "default"), current, basePrefix);
    }

    if (action === "enable") {
      if (priorTokens.length !== 2) return null;
      return buildCompletionItems(accountCandidates((a) => a.disabled), current, basePrefix);
    }

    if (action === "disable") {
      if (priorTokens.length !== 2) return null;
      return buildCompletionItems(accountCandidates((a) => !a.disabled), current, basePrefix);
    }

    if (action === "failover") {
      if (priorTokens.length === 2) {
        return buildCompletionItems(AGYRS_FAILOVER_MODES, current, basePrefix);
      }
      if (priorTokens.length === 3) {
        const toggle = priorTokens[2].toLowerCase();
        if (["on", "off", "true", "false", "1", "0"].includes(toggle)) {
          return buildCompletionItems(AGYRS_FAILOVER_COOLDOWNS, current, basePrefix);
        }
      }
      return null;
    }

    return null;
  }

  if (sub === "mode") {
    if (priorTokens.length === 1) {
      return buildCompletionItems(AGYRS_TOOL_MODES, current, basePrefix);
    }
    if (priorTokens.length === 2) {
      const toolMode = priorTokens[1].toLowerCase();
      if (toolMode === "bridged" || toolMode === "native-acp" || toolMode === "native") {
        return buildCompletionItems(AGYRS_PERMISSION_MODES, current, basePrefix);
      }
    }
    return null;
  }

  if (sub === "update") {
    const used = new Set(priorTokens.slice(1).map((t) => t.toLowerCase()));
    const remaining = AGYRS_UPDATE_FLAGS.filter((f) => {
      const bare = f.name.replace(/^--/, "");
      return !used.has(f.name) && !used.has(bare);
    });
    return buildCompletionItems(remaining, current, basePrefix);
  }

  if (sub === "login") {
    const accounts = getAccounts();
    if (priorTokens.length === 1) {
      const candidates = [
        { name: "add", description: "Add a new isolated account and sign in" },
        ...accounts
          .filter((a) => !a.disabled)
          .map((a) => {
            const desc = formatAccountCompletionDescription(a);
            return {
              name: a.id,
              description: desc ? `${desc} — re-authenticate` : "re-authenticate",
            };
          }),
        ...AGYRS_LOGIN_METHODS,
      ];
      return buildCompletionItems(candidates, current, basePrefix);
    }

    const firstArg = priorTokens[1].toLowerCase();
    if (KNOWN_LOGIN_METHODS.has(firstArg)) {
      return null;
    }

    if (firstArg === "add" || firstArg === "new") {
      // Position 2 is a new user-chosen account name.
      if (priorTokens.length === 2) return null;
      const extra = priorTokens.slice(3).map((t) => t.toLowerCase());
      if (extra.includes("--no-login")) return null;
      if (extra.some((t) => !t.startsWith("-"))) return null;
      return buildCompletionItems(
        [
          { name: "--no-login", description: "Create account without launching sign-in" },
          ...AGYRS_LOGIN_METHODS,
        ],
        current,
        basePrefix
      );
    }

    // `/agyrs login <name> ...`
    const extra = priorTokens.slice(2).map((t) => t.toLowerCase());
    if (extra.includes("--no-login")) return null;
    if (extra.some((t) => !t.startsWith("-"))) return null;
    const isExisting = accounts.some((a) => a.id.toLowerCase() === firstArg);
    const candidates = isExisting
      ? AGYRS_LOGIN_METHODS
      : [
          { name: "--no-login", description: "Create account without launching sign-in" },
          ...AGYRS_LOGIN_METHODS,
        ];
    return buildCompletionItems(candidates, current, basePrefix);
  }

  if (sub === "logout") {
    const accounts = getAccounts();
    const afterSub = priorTokens.slice(1);
    const hasKeep = afterSub.some((t) => t.toLowerCase() === "--keep");
    const targetToken = afterSub.find((t) => !t.startsWith("-"));

    if (!targetToken) {
      const candidates = accounts.map((a) => {
        const desc = formatAccountCompletionDescription(a);
        const actionHint =
          hasKeep || a.id === "default" || !a.isolatedHome ? "sign out" : "sign out & remove";
        return {
          name: a.id,
          description: desc ? `${desc} (${actionHint})` : actionHint,
        };
      });
      return buildCompletionItems(candidates, current, basePrefix);
    }

    if (!hasKeep) {
      const targetId = targetToken.toLowerCase();
      const acct = accounts.find((a) => a.id.toLowerCase() === targetId);
      const isIsolated = acct ? acct.id !== "default" && acct.isolatedHome !== false : targetId !== "default";
      if (isIsolated) {
        return buildCompletionItems(
          [{ name: "--keep", description: "Sign out only without removing the isolated account" }],
          current,
          basePrefix
        );
      }
    }
    return null;
  }

  return null;
}

export function suggestNextAccountName(accounts) {
  const existing = new Set(
    (Array.isArray(accounts) ? accounts : []).map((a) => String(a?.id || "").toLowerCase())
  );
  let idx = 2;
  while (existing.has(`account-${idx}`)) {
    idx += 1;
  }
  return `account-${idx}`;
}

function formatAccountPickerLabel(acct, actionHint) {
  const desc = formatAccountCompletionDescription(acct);
  const details = desc ? ` — ${desc}` : "";
  return actionHint ? `${acct.id}${details} (${actionHint})` : `${acct.id}${details}`;
}

async function fetchAccountStateForCommand(bridge) {
  try {
    const data = await bridge.request("account_list", { probe: false, usage: false });
    if (Array.isArray(data?.accounts) && data.accounts.length > 0) {
      return {
        accounts: data.accounts,
        activeAccount: data.activeAccount || data.accounts.find((a) => a.active)?.id || "default",
        autoFailover: data.autoFailover !== false,
        failoverCooldownSecs: Number(data.failoverCooldownSecs ?? 300),
      };
    }
  } catch {}
  const fallback = loadConfiguredAccountsSync();
  return {
    accounts: fallback,
    activeAccount: fallback.find((a) => a.active)?.id || "default",
    autoFailover: true,
    failoverCooldownSecs: 300,
  };
}

async function fetchAccountsForCommand(bridge) {
  const state = await fetchAccountStateForCommand(bridge);
  return state.accounts;
}

function loadModeSnapshotSync(stateDirOverride) {
  const stateDir =
    stateDirOverride ||
    process.env.AGYRS_OMP_STATE_DIR ||
    path.join(os.homedir(), ".omp", "agent", "agyrs-omp");
  try {
    const raw = fs.readFileSync(path.join(stateDir, "config.json"), "utf8");
    const parsed = JSON.parse(raw);
    return {
      toolMode: typeof parsed?.tool_mode === "string" ? parsed.tool_mode : "bridged",
      permissionMode: typeof parsed?.permission_mode === "string" ? parsed.permission_mode : "yolo",
    };
  } catch {
    return { toolMode: "bridged", permissionMode: "yolo" };
  }
}

export async function handleAgyrsLoginCommand(parts, { bridge, ctx, notify, onAuthChanged, refreshModels }) {
  const accounts = await fetchAccountsForCommand(bridge);
  const canPrompt = Boolean(ctx && ctx.hasUI !== false && typeof ctx.ui?.select === "function");

  const runAddAccount = async (name, { noLogin = false, method = "oauth-personal" } = {}) => {
    if (!noLogin) {
      notify(
        name
          ? `Creating isolated account '${name}' and starting Antigravity sign-in (${method})...`
          : `Starting Antigravity sign-in for a new account (${method})...`
      );
    }
    const res = await bridge.request("account_add", {
      ...(name ? { name } : {}),
      login: !noLogin,
      method,
    });
    if (noLogin) {
      onAuthChanged?.();
      notify(
        `Added isolated account '${res.account}'. Run '/agyrs login ${res.account}' to sign in.`
      );
      return;
    }
    let tierNote = "";
    let modelsRefreshed = false;
    if (refreshModels) {
      try {
        const mres = await refreshModels();
        if (Array.isArray(mres?.models) && mres.models.length > 0) {
          modelsRefreshed = true;
        }
        if (mres?.tierName) tierNote = ` (tier: ${mres.tierName})`;
      } catch {}
    }
    onAuthChanged?.({ modelsRefreshed });
    const who = res.email ? ` as ${res.email}` : "";
    notify(`Added and authenticated Antigravity account '${res.account}'${who}${tierNote} (now active).`);
  };

  const runLoginExisting = async (account, method = "oauth-personal") => {
    notify(
      `Starting Antigravity sign-in${account ? ` for account '${account}'` : ""} (${method})...`
    );
    const res = await bridge.request("login", {
      ...(account ? { account } : {}),
      method,
    });
    let tierNote = "";
    let modelsRefreshed = false;
    if (refreshModels) {
      try {
        const mres = await refreshModels();
        if (Array.isArray(mres?.models) && mres.models.length > 0) {
          modelsRefreshed = true;
        }
        if (mres?.tierName) tierNote = ` (tier: ${mres.tierName})`;
      } catch {}
    }
    onAuthChanged?.({ modelsRefreshed });
    const who = res.email ? ` as ${res.email}` : "";
    notify(
      `Authenticated Antigravity account '${res.account || account || "default"}'${who}${tierNote} (${res.method || method}).`
    );
  };

  const rawArgs = parts.slice(1);
  const noLogin = rawArgs.includes("--no-login");
  const positional = rawArgs.filter((p) => !p.startsWith("-"));

  // No arguments: interactive picker (add new account or re-authenticate existing enabled accounts)
  if (rawArgs.length === 0) {
    if (!canPrompt) {
      await runLoginExisting(undefined, "oauth-personal");
      return;
    }
    const enabledAccounts = accounts.filter((a) => !a.disabled);
    const ADD_NEW_LABEL = "+ Add new account (isolated login)";
    const labelToAccount = new Map();
    const existingLabels = enabledAccounts.map((acct) => {
      const hint = acct.email ? "re-authenticate" : "sign in";
      const label = formatAccountPickerLabel(acct, hint);
      labelToAccount.set(label, acct);
      return label;
    });
    const hasSignedInAccount = enabledAccounts.some((a) => Boolean(a.email));
    const options = hasSignedInAccount
      ? [ADD_NEW_LABEL, ...existingLabels]
      : [...existingLabels, ADD_NEW_LABEL];

    const choice = await ctx.ui.select("Antigravity Login", options);
    if (!choice) return;

    if (choice === ADD_NEW_LABEL) {
      await runAddAccount(null, { noLogin: false, method: "oauth-personal" });
      return;
    }

    const picked = labelToAccount.get(choice);
    await runLoginExisting(picked?.id, "oauth-personal");
    return;
  }

  // Flag-only `/agyrs login --no-login` -> create a new isolated account without launching OAuth
  if (positional.length === 0) {
    if (noLogin) {
      await runAddAccount(suggestNextAccountName(accounts), {
        noLogin: true,
        method: "oauth-personal",
      });
      return;
    }
    notify("Usage: /agyrs login [add] [name] [--no-login] [method]");
    return;
  }

  const arg1 = positional[0];
  const arg1Lower = arg1.toLowerCase();

  // `/agyrs login <method>` -> sign into active account with that method
  if (KNOWN_LOGIN_METHODS.has(arg1Lower)) {
    await runLoginExisting(undefined, arg1Lower);
    return;
  }

  // `/agyrs login add [name] [--no-login] [method]`
  if (arg1Lower === "add" || arg1Lower === "new") {
    const rest = positional.slice(1);
    let explicitName = null;
    let method = "oauth-personal";
    if (rest.length === 1) {
      if (KNOWN_LOGIN_METHODS.has(rest[0].toLowerCase())) {
        method = rest[0].toLowerCase();
      } else {
        explicitName = rest[0];
      }
    } else if (rest.length >= 2) {
      explicitName = rest[0];
      method = rest[1].toLowerCase();
    }
    const name = explicitName || (noLogin ? suggestNextAccountName(accounts) : null);
    await runAddAccount(name, { noLogin, method });
    return;
  }

  // `/agyrs login <account_name> [--no-login] [method]`
  const method = positional[1]?.toLowerCase() || "oauth-personal";
  const existing = accounts.find((a) => a.id.toLowerCase() === arg1Lower);
  if (existing) {
    await runLoginExisting(existing.id, method);
  } else {
    await runAddAccount(arg1, { noLogin, method });
  }
}

export async function handleAgyrsLogoutCommand(parts, { bridge, ctx, notify, onAuthChanged }) {
  const accounts = await fetchAccountsForCommand(bridge);
  const canPrompt = Boolean(ctx && ctx.hasUI !== false && typeof ctx.ui?.select === "function");

  const runLogoutOrRemove = async (acct, targetName, { keep = false } = {}) => {
    const id = acct?.id || targetName;
    const isIsolated = acct
      ? acct.id !== "default" && acct.isolatedHome !== false
      : Boolean(id && id.toLowerCase() !== "default");

    if (isIsolated && !keep) {
      // Rust `remove_account` already signs out remotely, purges credentials, and removes the profile.
      const res = await bridge.request("account_remove", { name: id });
      onAuthChanged?.();
      const warnings = [
        res?.logoutWarning ? `remote sign-out failed (${res.logoutWarning})` : null,
        res?.cleanupWarning ? `directory cleanup incomplete (${res.cleanupWarning})` : null,
      ].filter(Boolean);
      if (warnings.length > 0) {
        notify(
          `Removed Antigravity account '${res.removed}', with warning: ${warnings.join("; ")}. Active account: ${res.activeAccount}`
        );
      } else {
        notify(
          `Signed out and removed Antigravity account '${res.removed}'. Active account: ${res.activeAccount}`
        );
      }
      return;
    }

    const res = await bridge.request("logout", id ? { account: id } : {});
    onAuthChanged?.();
    notify(`Logged out of Antigravity account '${res.account || id || "default"}'.`);
  };

  const keep = parts.includes("--keep");
  const targetArg = parts.slice(1).find((p) => !p.startsWith("-"));

  // No account specified: interactive picker (just like OMP's `/logout`)
  if (!targetArg) {
    if (!canPrompt) {
      await runLogoutOrRemove(null, undefined, { keep: true });
      return;
    }
    const labelToAccount = new Map();
    const options = accounts.map((acct) => {
      const isIsolated = acct.id !== "default" && acct.isolatedHome !== false;
      const hint = isIsolated && !keep ? "sign out & remove" : "sign out";
      const label = formatAccountPickerLabel(acct, hint);
      labelToAccount.set(label, acct);
      return label;
    });
    const choice = await ctx.ui.select("Antigravity Logout", options);
    if (!choice) return;

    const picked = labelToAccount.get(choice);
    await runLogoutOrRemove(picked, picked?.id, { keep });
    return;
  }

  const existing = accounts.find((a) => a.id.toLowerCase() === targetArg.toLowerCase()) || null;
  await runLogoutOrRemove(existing, targetArg, { keep });
}

export async function handleAgyrsAccountCommand(
  parts,
  { bridge, ctx, notify, onAuthChanged, refreshModels }
) {
  const canSelect = Boolean(ctx && ctx.hasUI !== false && typeof ctx.ui?.select === "function");
  const canInput = Boolean(ctx && ctx.hasUI !== false && typeof ctx.ui?.input === "function");

  const pickAccount = async (title, accounts, { actionHint, emptyMessage } = {}) => {
    if (accounts.length === 0) {
      if (emptyMessage) notify(emptyMessage);
      return null;
    }
    const labelToAccount = new Map();
    const options = accounts.map((acct) => {
      const label = formatAccountPickerLabel(acct, actionHint);
      labelToAccount.set(label, acct);
      return label;
    });
    const choice = await ctx.ui.select(title, options);
    if (!choice) return null;
    return labelToAccount.get(choice) || null;
  };

  let action = parts[1]?.toLowerCase();

  // Bare `/agyrs account`: interactive action picker in TUI, or list in headless mode.
  if (!action) {
    if (!canSelect) {
      action = "list";
    } else {
      const state = await fetchAccountStateForCommand(bridge);
      const failoverBadge = `${state.autoFailover ? "on" : "off"}, ${state.failoverCooldownSecs}s`;
      const actionMap = new Map([
        [`Switch active account (current: ${state.activeAccount})`, "use"],
        ["Add a new isolated account", "add"],
        ["List accounts & sign-in status", "list"],
        ["Check quota usage", "usage"],
        ["Disable an account", "disable"],
        ["Enable an account", "enable"],
        ["Remove an isolated account", "remove"],
        [`Configure auto-failover (${failoverBadge})`, "failover"],
      ]);
      const picked = await ctx.ui.select("Antigravity Accounts", [...actionMap.keys()]);
      if (!picked) return;
      action = actionMap.get(picked);
    }
  }

  if (action === "list" || action === "ls" || action === "status") {
    const includeUsage = parts.includes("--usage") || parts.includes("usage");
    const res = await bridge.request("account_list", { probe: true, usage: includeUsage });
    notify(formatAccountList(res));
    return;
  }

  if (action === "add") {
    const rawArgs = parts.slice(2);
    const noLogin = rawArgs.includes("--no-login");
    const positional = rawArgs.filter((p) => !p.startsWith("-"));
    let name = null;
    let method = "oauth-personal";
    if (positional.length === 1) {
      if (KNOWN_LOGIN_METHODS.has(positional[0].toLowerCase())) {
        method = positional[0].toLowerCase();
      } else {
        name = positional[0];
      }
    } else if (positional.length >= 2) {
      name = positional[0];
      method = positional[1].toLowerCase();
    }
    if (!name && noLogin) {
      notify("Usage: /agyrs account add <name> --no-login");
      return;
    }
    if (!noLogin) {
      notify(
        name
          ? `Creating isolated account '${name}' and starting Antigravity sign-in (${method})...`
          : `Starting Antigravity sign-in for a new account (${method})...`
      );
    }
    const res = await bridge.request("account_add", {
      ...(name ? { name } : {}),
      login: !noLogin,
      method,
    });
    if (noLogin) {
      onAuthChanged?.();
      notify(`Added isolated account '${res.account}'. Run '/agyrs login ${res.account}' to sign in.`);
    } else {
      let tierNote = "";
      let modelsRefreshed = false;
      if (refreshModels) {
        try {
          const mres = await refreshModels();
          if (Array.isArray(mres?.models) && mres.models.length > 0) {
            modelsRefreshed = true;
          }
          if (mres?.tierName) tierNote = ` (tier: ${mres.tierName})`;
        } catch {}
      }
      onAuthChanged?.({ modelsRefreshed });
      const who = res.email ? ` as ${res.email}` : "";
      notify(`Added and authenticated Antigravity account '${res.account}'${who}${tierNote} (now active).`);
    }
    return;
  }

  if (action === "use" || action === "switch") {
    let name = parts[2];
    if (!name) {
      if (!canSelect) {
        notify("Usage: /agyrs account use <name>");
        return;
      }
      const { accounts } = await fetchAccountStateForCommand(bridge);
      const enabledAccounts = accounts.filter((a) => !a.disabled);
      const picked = await pickAccount("Switch Active Antigravity Account", enabledAccounts, {
        emptyMessage: "No enabled Antigravity accounts available. Run /agyrs login to sign in.",
      });
      if (!picked) return;
      name = picked.id;
    }
    const res = await bridge.request("account_use", { name });
    let tierNote = "";
    let modelsRefreshed = false;
    if (refreshModels) {
      try {
        const mres = await refreshModels();
        if (Array.isArray(mres?.models) && mres.models.length > 0) {
          modelsRefreshed = true;
        }
        if (mres?.tierName) tierNote = ` (tier: ${mres.tierName})`;
      } catch {}
    }
    onAuthChanged?.({ modelsRefreshed });
    const emailNote = res.email ? ` (${res.email})` : "";
    notify(`Active Antigravity account: ${res.activeAccount}${emailNote}${tierNote}`);
    return;
  }

  if (action === "login") {
    await handleAgyrsLoginCommand(["login", ...parts.slice(2)], {
      bridge,
      ctx,
      notify,
      onAuthChanged,
      refreshModels,
    });
    return;
  }

  if (action === "logout") {
    await handleAgyrsLogoutCommand(["logout", ...parts.slice(2)], {
      bridge,
      ctx,
      notify,
      onAuthChanged,
    });
    return;
  }

  if (action === "remove" || action === "rm" || action === "delete") {
    let name = parts[2];
    if (!name) {
      if (!canSelect) {
        notify("Usage: /agyrs account remove <name>");
        return;
      }
      const { accounts } = await fetchAccountStateForCommand(bridge);
      const removable = accounts.filter((a) => a.id !== "default" && a.isolatedHome !== false);
      const picked = await pickAccount("Remove Isolated Antigravity Account", removable, {
        actionHint: "remove",
        emptyMessage:
          "No removable isolated accounts. Use /agyrs logout default to sign out of the built-in account.",
      });
      if (!picked) return;
      name = picked.id;
    }
    const res = await bridge.request("account_remove", { name });
    onAuthChanged?.();
    const warnings = [
      res?.logoutWarning ? `remote sign-out failed (${res.logoutWarning})` : null,
      res?.cleanupWarning ? `directory cleanup incomplete (${res.cleanupWarning})` : null,
    ].filter(Boolean);
    if (warnings.length > 0) {
      notify(
        `Removed account '${res.removed}', with warning: ${warnings.join("; ")}. Active account: ${res.activeAccount}`
      );
    } else {
      notify(`Removed account '${res.removed}'. Active account: ${res.activeAccount}`);
    }
    return;
  }

  if (action === "enable" || action === "disable") {
    let name = parts[2];
    if (!name) {
      if (!canSelect) {
        notify(`Usage: /agyrs account ${action} <name>`);
        return;
      }
      const { accounts } = await fetchAccountStateForCommand(bridge);
      if (action === "enable") {
        const disabledAccounts = accounts.filter((a) => a.disabled);
        const picked = await pickAccount("Enable Antigravity Account", disabledAccounts, {
          actionHint: "enable",
          emptyMessage: "All Antigravity accounts are already enabled.",
        });
        if (!picked) return;
        name = picked.id;
      } else {
        const enabledAccounts = accounts.filter((a) => !a.disabled);
        if (enabledAccounts.length <= 1) {
          const only = enabledAccounts[0]?.id || "default";
          notify(
            `Cannot disable '${only}': at least one Antigravity account must remain enabled. Add another account with /agyrs login first.`
          );
          return;
        }
        const picked = await pickAccount("Disable Antigravity Account", enabledAccounts, {
          actionHint: "disable",
        });
        if (!picked) return;
        name = picked.id;
      }
    }
    const res = await bridge.request("account_set_enabled", {
      name,
      enabled: action === "enable",
    });
    onAuthChanged?.();
    notify(
      `Account '${res.account}' ${res.disabled ? "disabled" : "enabled"}. Active account: ${res.activeAccount}`
    );
    return;
  }

  if (action === "usage") {
    const name = parts[2] && !parts[2].startsWith("-") ? parts[2] : undefined;
    const res = await bridge.request("account_usage", { name });
    notify(formatAccountUsage(res));
    return;
  }

  if (action === "failover") {
    const toggleRaw = parts[2]?.toLowerCase();
    if (!toggleRaw) {
      const current = await bridge.request("account_failover", {});
      if (!canSelect) {
        notify(
          `Auto-failover: ${current.autoFailover ? "on" : "off"} (cooldown: ${current.failoverCooldownSecs}s)`
        );
        return;
      }
      const isOn = current.autoFailover !== false;
      const curCd = Number(current.failoverCooldownSecs ?? 300);
      const toggleLabel = isOn ? "Turn auto-failover OFF" : "Turn auto-failover ON";
      const optionActions = new Map([[toggleLabel, { kind: "toggle", enabled: !isOn }]]);
      for (const preset of AGYRS_FAILOVER_COOLDOWNS) {
        const secs = Number(preset.name);
        const curTag = secs === curCd ? " [current]" : "";
        const label = `Cooldown: ${secs}s — ${preset.description}${curTag}`;
        optionActions.set(label, { kind: "cooldown", cooldownSecs: secs });
      }
      if (canInput) {
        optionActions.set("Custom cooldown (seconds)...", { kind: "custom" });
      }
      const title = `Antigravity Auto-Failover (currently ${isOn ? "on" : "off"}, ${curCd}s cooldown)`;
      const choice = await ctx.ui.select(title, [...optionActions.keys()]);
      if (!choice) return;
      const picked = optionActions.get(choice);
      if (!picked) return;

      let patch;
      if (picked.kind === "toggle") {
        patch = { enabled: picked.enabled };
      } else if (picked.kind === "cooldown") {
        patch = { cooldownSecs: picked.cooldownSecs };
      } else if (picked.kind === "custom") {
        const entered = await ctx.ui.input(
          "Failover cooldown in seconds (15-3600)",
          `Current: ${curCd}`
        );
        if (entered === undefined) return;
        const parsed = Number.parseInt(entered.trim(), 10);
        if (!Number.isFinite(parsed) || parsed < 15 || parsed > 3600) {
          notify("Cooldown must be a number between 15 and 3600 seconds.");
          return;
        }
        patch = { cooldownSecs: parsed };
      }
      const updated = await bridge.request("account_failover", patch);
      onAuthChanged?.();
      notify(
        `Auto-failover: ${updated.autoFailover ? "on" : "off"} (cooldown: ${updated.failoverCooldownSecs}s)`
      );
      return;
    }

    let enabled;
    let cooldownRaw;
    if (toggleRaw === "on" || toggleRaw === "true" || toggleRaw === "1") {
      enabled = true;
      cooldownRaw = parts[3];
    } else if (toggleRaw === "off" || toggleRaw === "false" || toggleRaw === "0") {
      enabled = false;
      cooldownRaw = parts[3];
    } else if (/^-?\d+$/.test(toggleRaw)) {
      cooldownRaw = toggleRaw;
    } else {
      notify("Usage: /agyrs account failover [on|off] [cooldown_secs]");
      return;
    }

    let cooldownSecs;
    if (cooldownRaw !== undefined) {
      if (!/^\d+$/.test(cooldownRaw)) {
        notify("Cooldown must be a number between 15 and 3600 seconds. Usage: /agyrs account failover [on|off] [cooldown_secs]");
        return;
      }
      const parsedCooldown = Number.parseInt(cooldownRaw, 10);
      if (!Number.isFinite(parsedCooldown) || parsedCooldown < 15 || parsedCooldown > 3600) {
        notify("Cooldown must be a number between 15 and 3600 seconds.");
        return;
      }
      cooldownSecs = parsedCooldown;
    }

    const patch = {};
    if (enabled !== undefined) patch.enabled = enabled;
    if (cooldownSecs !== undefined) patch.cooldownSecs = cooldownSecs;
    const res = await bridge.request("account_failover", patch);
    onAuthChanged?.();
    notify(
      `Auto-failover: ${res.autoFailover ? "on" : "off"} (cooldown: ${res.failoverCooldownSecs}s)`
    );
    return;
  }

  notify(
    "Account commands: /agyrs account <list|add|use|login|logout|remove|usage|enable|disable|failover>"
  );
}

export async function handleAgyrsModeCommand(parts, { bridge, ctx, notify, onConfigChanged }) {
  let toolMode = parts[1];
  let permissionMode = parts[2];

  if (!toolMode) {
    const canSelect = Boolean(ctx && ctx.hasUI !== false && typeof ctx.ui?.select === "function");
    if (!canSelect) {
      notify("Usage: /agyrs mode <bridged|native-acp> [yolo|auto-edit|default]");
      return;
    }
    const cur = loadModeSnapshotSync();
    const choices = [
      {
        toolMode: "bridged",
        permissionMode: "yolo",
        label: "bridged — Bridge OMP tools via loopback MCP (recommended)",
        active: cur.toolMode === "bridged",
      },
      {
        toolMode: "native-acp",
        permissionMode: "yolo",
        label: "native-acp (yolo) — Native Antigravity tools, auto-approve all",
        active: cur.toolMode === "native-acp" && cur.permissionMode === "yolo",
      },
      {
        toolMode: "native-acp",
        permissionMode: "auto-edit",
        label: "native-acp (auto-edit) — Native tools, auto-approve reads & edits",
        active: cur.toolMode === "native-acp" && cur.permissionMode === "auto-edit",
      },
      {
        toolMode: "native-acp",
        permissionMode: "default",
        label: "native-acp (default) — Native tools, prompt before running",
        active: cur.toolMode === "native-acp" && cur.permissionMode === "default",
      },
    ];
    const labelMap = new Map();
    const labels = choices.map((c) => {
      const text = c.active ? `${c.label} [current]` : c.label;
      labelMap.set(text, c);
      return text;
    });
    const picked = await ctx.ui.select(
      `Antigravity Tool Mode (current: ${cur.toolMode} / ${cur.permissionMode})`,
      labels
    );
    if (!picked) return;
    const selected = labelMap.get(picked);
    toolMode = selected.toolMode;
    permissionMode = selected.permissionMode;
  }

  const updated = await bridge.request("set_config", {
    toolMode,
    ...(permissionMode ? { permissionMode } : {}),
  });
  onConfigChanged?.();
  notify(
    `Updated agyrs-omp config: toolMode=${updated.tool_mode}, permissionMode=${updated.permission_mode}`
  );
}

export function resolveSidecarBinary() {
  const exeName = process.platform === "win32" ? "agyrs-omp.exe" : "agyrs-omp";
  const envBin = process.env.AGYRS_OMP_BIN?.trim();
  if (envBin) {
    try {
      fs.accessSync(envBin, fs.constants.X_OK);
      return envBin;
    } catch {
      throw new Error(
        `AGYRS_OMP_BIN is set to '${envBin}', but the file does not exist or is not executable.`
      );
    }
  }

  const stateDir =
    process.env.AGYRS_OMP_STATE_DIR ||
    path.join(os.homedir(), ".omp", "agent", "agyrs-omp");
  const candidates = [
    path.join(REPO_ROOT, "bin", exeName),
    path.join(REPO_ROOT, "target", "release", exeName),
    path.join(REPO_ROOT, "target", "debug", exeName),
    path.join(stateDir, "bin", exeName),
  ];

  for (const candidate of candidates) {
    try {
      fs.accessSync(candidate, fs.constants.X_OK);
      return candidate;
    } catch {}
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

export const IMAGE_MESSAGE_TYPE = "agyrs-nano-banana-image";
export const IMAGE_LOADING_WIDGET_KEY = "agyrs-nano-banana-loading";
export const TURN_ACTIVITY_WIDGET_KEY = "agyrs-acp-turn-activity";
export const TURN_ACTIVITY_SHOW_DELAY_MS = 4000;
export const TURN_ACTIVITY_CONNECTING_DELAY_MS = 12000;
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
const IMAGE_PULSE_INTERVAL_MS = 140;
const MAX_PREVIEW_IMAGE_BYTES = 20 * 1024 * 1024;
const MAX_BLOB_CACHE_ENTRIES = 64;
const inlineImageBlobCache = new Map();
let activeLoadingWidgetToken = 0;
let activeTurnActivityToken = 0;
const NOOP_TURN_ACTIVITY = Object.freeze({ noteActivity() {}, stop() {} });

async function loadHostTui() {
  try {
    const [tui, blobs] = await Promise.all([
      import("@oh-my-pi/pi-tui"),
      import("@oh-my-pi/pi-tui/native/blobs"),
    ]);
    if (typeof tui?.jsx === "function" && typeof blobs?.registerBlob === "function") {
      return { tui, blobs };
    }
  } catch {
    // Running outside OMP (e.g. unit tests) or host without pi-tui subpaths.
  }
  return null;
}

function toUint8Array(bytes) {
  if (!bytes) return null;
  if (bytes instanceof Uint8Array) return bytes;
  if (bytes instanceof ArrayBuffer) return new Uint8Array(bytes);
  return null;
}

export function sniffImageMimeFromBytes(bytes, filePath = "") {
  const b = toUint8Array(bytes);
  if (b) {
    if (
      b.length >= 8 &&
      b[0] === 0x89 &&
      b[1] === 0x50 &&
      b[2] === 0x4e &&
      b[3] === 0x47 &&
      b[4] === 0x0d &&
      b[5] === 0x0a &&
      b[6] === 0x1a &&
      b[7] === 0x0a
    ) {
      return "image/png";
    }
    if (b.length >= 3 && b[0] === 0xff && b[1] === 0xd8 && b[2] === 0xff) {
      return "image/jpeg";
    }
    if (
      b.length >= 6 &&
      b[0] === 0x47 &&
      b[1] === 0x49 &&
      b[2] === 0x46 &&
      b[3] === 0x38 &&
      (b[4] === 0x37 || b[4] === 0x39) &&
      b[5] === 0x61
    ) {
      return "image/gif";
    }
    if (
      b.length >= 12 &&
      b[0] === 0x52 &&
      b[1] === 0x49 &&
      b[2] === 0x46 &&
      b[3] === 0x46 &&
      b[8] === 0x57 &&
      b[9] === 0x45 &&
      b[10] === 0x42 &&
      b[11] === 0x50
    ) {
      return "image/webp";
    }
  }
  const ext = path.extname(String(filePath || "")).toLowerCase();
  if (ext === ".jpg" || ext === ".jpeg") return "image/jpeg";
  if (ext === ".webp") return "image/webp";
  if (ext === ".gif") return "image/gif";
  return "image/png";
}

export function readImageDimensions(bytes) {
  const b = toUint8Array(bytes);
  if (!b || b.length < 10) return null;

  // PNG: 8-byte signature + IHDR chunk (width at 16..19, height at 20..23)
  if (
    b.length >= 24 &&
    b[0] === 0x89 &&
    b[1] === 0x50 &&
    b[2] === 0x4e &&
    b[3] === 0x47 &&
    b[4] === 0x0d &&
    b[5] === 0x0a &&
    b[6] === 0x1a &&
    b[7] === 0x0a
  ) {
    const width = ((b[16] << 24) | (b[17] << 16) | (b[18] << 8) | b[19]) >>> 0;
    const height = ((b[20] << 24) | (b[21] << 16) | (b[22] << 8) | b[23]) >>> 0;
    return width > 0 && height > 0 ? { width, height } : null;
  }

  // GIF87a / GIF89a
  if (
    b[0] === 0x47 &&
    b[1] === 0x49 &&
    b[2] === 0x46 &&
    b[3] === 0x38 &&
    (b[4] === 0x37 || b[4] === 0x39) &&
    b[5] === 0x61
  ) {
    const width = b[6] | (b[7] << 8);
    const height = b[8] | (b[9] << 8);
    return width > 0 && height > 0 ? { width, height } : null;
  }

  // WebP (RIFF....WEBP)
  if (
    b.length >= 30 &&
    b[0] === 0x52 &&
    b[1] === 0x49 &&
    b[2] === 0x46 &&
    b[3] === 0x46 &&
    b[8] === 0x57 &&
    b[9] === 0x45 &&
    b[10] === 0x42 &&
    b[11] === 0x50
  ) {
    const chunk = String.fromCharCode(b[12], b[13], b[14], b[15]);
    if (chunk === "VP8X") {
      const width = 1 + (b[24] | (b[25] << 8) | (b[26] << 16));
      const height = 1 + (b[27] | (b[28] << 8) | (b[29] << 16));
      return width > 0 && height > 0 ? { width, height } : null;
    }
    if (chunk === "VP8L" && b[20] === 0x2f) {
      const bits = (b[21] | (b[22] << 8) | (b[23] << 16) | (b[24] << 24)) >>> 0;
      const width = (bits & 0x3fff) + 1;
      const height = ((bits >>> 14) & 0x3fff) + 1;
      return width > 0 && height > 0 ? { width, height } : null;
    }
    if (chunk === "VP8 " && b[23] === 0x9d && b[24] === 0x01 && b[25] === 0x2a) {
      const width = (b[26] | (b[27] << 8)) & 0x3fff;
      const height = (b[28] | (b[29] << 8)) & 0x3fff;
      return width > 0 && height > 0 ? { width, height } : null;
    }
  }

  // JPEG: walk markers to find SOF frame header
  if (b[0] === 0xff && b[1] === 0xd8) {
    let i = 2;
    while (i + 1 < b.length) {
      while (i < b.length && b[i] !== 0xff) i++;
      while (i < b.length && b[i] === 0xff) i++;
      if (i >= b.length) break;
      const marker = b[i++];
      if (marker === 0xd9 || marker === 0xda) break; // EOI / SOS
      if (marker === 0x01 || (marker >= 0xd0 && marker <= 0xd8)) continue;
      if (i + 1 >= b.length) break;
      const segLen = (b[i] << 8) | b[i + 1];
      if (segLen < 2 || i + segLen > b.length) break;
      const isSof =
        (marker >= 0xc0 && marker <= 0xc3) ||
        (marker >= 0xc5 && marker <= 0xc7) ||
        (marker >= 0xc9 && marker <= 0xcb) ||
        (marker >= 0xcd && marker <= 0xcf);
      if (isSof && i + 7 <= b.length) {
        const height = (b[i + 3] << 8) | b[i + 4];
        const width = (b[i + 5] << 8) | b[i + 6];
        return width > 0 && height > 0 ? { width, height } : null;
      }
      i += segLen;
    }
  }

  return null;
}

export function formatPromptSnippet(prompt, maxLen = 72) {
  const clean = String(prompt || "")
    .replace(/\s+/g, " ")
    .trim();
  if (!clean) return "";
  if (clean.length <= maxLen) return clean;
  return `${clean.slice(0, Math.max(1, maxLen - 1)).trimEnd()}…`;
}

function setBoundedBlobCache(key, value) {
  if (!key) return;
  if (inlineImageBlobCache.size >= MAX_BLOB_CACHE_ENTRIES && !inlineImageBlobCache.has(key)) {
    const oldest = inlineImageBlobCache.keys().next().value;
    if (oldest !== undefined) inlineImageBlobCache.delete(oldest);
  }
  inlineImageBlobCache.set(key, value);
}

function registerInlineImageBytes(bytes, mimeType, filePath, hostTui) {
  const u8 = toUint8Array(bytes);
  if (!u8 || u8.length === 0 || !hostTui?.blobs?.registerBlob) return null;
  const dims = readImageDimensions(u8);
  if (!dims) return null;
  const mime = mimeType || sniffImageMimeFromBytes(u8, filePath);
  const blobId = hostTui.blobs.registerBlob(u8, mime);
  return {
    blobId,
    width: dims.width,
    height: dims.height,
    mimeType: mime,
    path: filePath || "",
    alt: filePath ? path.basename(filePath) : "Nano Banana image",
  };
}

function resolveInlineImageFromBase64(img, hostTui) {
  if (!img?.data || !hostTui?.blobs?.registerBlob) return null;
  try {
    const buf = Buffer.from(img.data, "base64");
    const u8 = new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
    const spec = registerInlineImageBytes(u8, img.mimeType, img.path, hostTui);
    if (spec && img.path) {
      try {
        const st = fs.statSync(img.path);
        setBoundedBlobCache(`file:${img.path}:${st.mtimeMs}:${st.size}`, spec);
      } catch {
        setBoundedBlobCache(`path:${img.path}`, spec);
      }
    }
    return spec;
  } catch {
    return null;
  }
}

function resolveInlineImageFromPath(filePath, hostTui) {
  if (!filePath || !hostTui?.blobs?.registerBlob) return null;
  try {
    const st = fs.statSync(filePath);
    if (!st.isFile() || st.size === 0 || st.size > MAX_PREVIEW_IMAGE_BYTES) return null;
    const cacheKey = `file:${filePath}:${st.mtimeMs}:${st.size}`;
    const cached = inlineImageBlobCache.get(cacheKey);
    if (cached) return cached;
    const buf = fs.readFileSync(filePath);
    const u8 = new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
    const spec = registerInlineImageBytes(u8, undefined, filePath, hostTui);
    if (spec) setBoundedBlobCache(cacheKey, spec);
    return spec;
  } catch {
    return inlineImageBlobCache.get(`path:${filePath}`) || null;
  }
}

export function collectInlineImageSpecs({ savedPaths = [], images = [] }, hostTui) {
  if (!hostTui?.blobs?.registerBlob) return [];
  const specs = [];
  const seenPaths = new Set();

  if (Array.isArray(images)) {
    for (const img of images) {
      const spec = resolveInlineImageFromBase64(img, hostTui);
      if (spec) {
        specs.push(spec);
        if (spec.path) seenPaths.add(spec.path);
      }
    }
  }

  if (Array.isArray(savedPaths)) {
    for (const p of savedPaths) {
      if (!p || seenPaths.has(p)) continue;
      const spec = resolveInlineImageFromPath(p, hostTui);
      if (spec) {
        specs.push(spec);
        seenPaths.add(p);
      }
    }
  }

  return specs;
}

export function buildPulsingStatusSpans({ frameIndex = 0, label, prompt, startedAt, now = Date.now() }) {
  const frame = IMAGE_PULSE_FRAMES[Math.abs(Math.floor(frameIndex)) % IMAGE_PULSE_FRAMES.length];
  const spans = [
    { t: frame.glyph, s: frame.tone },
    { t: ` ${label || "Generating image with Antigravity Nano Banana…"}`, s: "accent" },
  ];
  const snippet = formatPromptSnippet(prompt, 64);
  if (snippet) {
    spans.push({ t: " · ", s: "dim" }, { t: snippet, s: "muted" });
  }
  if (typeof startedAt === "number" && Number.isFinite(startedAt)) {
    const elapsedSecs = Math.max(0, Math.floor((now - startedAt) / 1000));
    if (elapsedSecs > 0) {
      spans.push({ t: ` (${elapsedSecs}s)`, s: "dim" });
    }
  }
  return spans;
}

export function startImageLoadingIndicator(
  ctx,
  { hostTui, prompt = "", label = "Generating image with Antigravity Nano Banana…" } = {}
) {
  const token = ++activeLoadingWidgetToken;
  const startedAt = Date.now();
  let stopped = false;
  let timer = null;

  const clearTimer = () => {
    if (timer !== null) {
      clearInterval(timer);
      timer = null;
    }
  };

  const canUseWidget = Boolean(ctx && ctx.hasUI !== false && typeof ctx.ui?.setWidget === "function");

  if (canUseWidget) {
    if (hostTui?.tui?.jsx && hostTui?.tui?.signal) {
      const tick = hostTui.tui.signal(0);
      timer = setInterval(() => {
        if (!stopped) tick.set(tick() + 1);
      }, IMAGE_PULSE_INTERVAL_MS);
      timer.unref?.();

      ctx.ui.setWidget(
        IMAGE_LOADING_WIDGET_KEY,
        () => {
          hostTui.tui.onCleanup?.(clearTimer);
          return hostTui.tui.jsx("text", {
            spans: () =>
              buildPulsingStatusSpans({
                frameIndex: tick(),
                label,
                prompt,
                startedAt,
              }),
          });
        },
        { placement: "aboveEditor" }
      );
    } else {
      const snippet = formatPromptSnippet(prompt, 64);
      ctx.ui.setWidget(
        IMAGE_LOADING_WIDGET_KEY,
        [snippet ? `◉ ${label} · ${snippet}` : `◉ ${label}`],
        { placement: "aboveEditor" }
      );
    }
  } else if (typeof ctx?.ui?.notify === "function") {
    ctx.ui.notify(label);
  }

  return function stopImageLoadingIndicator() {
    if (stopped) return;
    stopped = true;
    clearTimer();
    if (canUseWidget && activeLoadingWidgetToken === token) {
      try {
        ctx.ui.setWidget(IMAGE_LOADING_WIDGET_KEY, undefined);
      } catch {
        // Ignore teardown races if session already switched or closed.
      }
    }
  };
}

export function buildTurnActivitySpans({
  frameIndex = 0,
  phase = "connecting",
  silentSinceMs,
  now = Date.now(),
  elapsedAfterMs = TURN_ACTIVITY_ELAPSED_AFTER_MS,
  warnAfterMs = TURN_ACTIVITY_WARN_AFTER_MS,
}) {
  const frame = IMAGE_PULSE_FRAMES[Math.abs(Math.floor(frameIndex)) % IMAGE_PULSE_FRAMES.length];
  const silentMs =
    typeof silentSinceMs === "number" && Number.isFinite(silentSinceMs)
      ? Math.max(0, now - silentSinceMs)
      : 0;
  const elapsedSecs = Math.floor(silentMs / 1000);
  const isLongWait = silentMs >= warnAfterMs;
  const showElapsed = (isLongWait || silentMs >= elapsedAfterMs) && elapsedSecs > 0;
  const isPostStream = phase === "post_stream";

  const label = isLongWait
    ? "Still working"
    : isPostStream
      ? "Preparing tool call…"
      : "Thinking…";

  const spans = [
    { t: frame.glyph, s: isLongWait ? "warning" : "dim" },
    { t: ` ${label}`, s: isLongWait ? "warning" : "muted" },
  ];
  if (showElapsed) {
    spans.push({ t: ` (${elapsedSecs}s)`, s: "dim" });
  }
  if (isLongWait) {
    spans.push({ t: " · Esc to cancel", s: "muted" });
  }
  return spans;
}

export function formatTurnActivityWorkingMessage({
  phase = "connecting",
  silentSinceMs,
  now = Date.now(),
  elapsedAfterMs = TURN_ACTIVITY_ELAPSED_AFTER_MS,
  warnAfterMs = TURN_ACTIVITY_WARN_AFTER_MS,
}) {
  const silentMs =
    typeof silentSinceMs === "number" && Number.isFinite(silentSinceMs)
      ? Math.max(0, now - silentSinceMs)
      : 0;
  const elapsedSecs = Math.floor(silentMs / 1000);
  const isLongWait = silentMs >= warnAfterMs;
  if (isLongWait) {
    const warnSuffix = elapsedSecs > 0 ? ` (${elapsedSecs}s)` : "";
    return `Still working${warnSuffix} — Esc to cancel`;
  }
  const suffix = silentMs >= elapsedAfterMs && elapsedSecs > 0 ? ` (${elapsedSecs}s)` : "";
  if (phase === "post_stream") {
    return `Preparing tool call${suffix}…`;
  }
  return `Thinking${suffix}…`;
}

export function startTurnActivityMonitor(
  ctx,
  {
    hostTui = null,
    showDelayMs = TURN_ACTIVITY_SHOW_DELAY_MS,
    connectingDelayMs = TURN_ACTIVITY_CONNECTING_DELAY_MS,
    elapsedAfterMs = TURN_ACTIVITY_ELAPSED_AFTER_MS,
    warnAfterMs = TURN_ACTIVITY_WARN_AFTER_MS,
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

  const token = ++activeTurnActivityToken;
  let stopped = false;
  let visible = false;
  let didSetWorking = false;
  let lastWorkingText = null;
  let phase = "connecting";
  let silentSinceMs = Date.now();
  let delayTimer = null;
  let pulseTimer = null;

  const clearTimers = () => {
    if (delayTimer !== null) {
      clearTimeout(delayTimer);
      delayTimer = null;
    }
    if (pulseTimer !== null) {
      clearInterval(pulseTimer);
      pulseTimer = null;
    }
  };

  const syncWorkingMessage = (now = Date.now()) => {
    if (!canSetWorking || activeTurnActivityToken !== token) return;
    const text = formatTurnActivityWorkingMessage({
      phase,
      silentSinceMs,
      now,
      elapsedAfterMs,
      warnAfterMs,
    });
    if (text === lastWorkingText) return;
    lastWorkingText = text;
    didSetWorking = true;
    try {
      ctx.ui.setWorkingMessage(text);
    } catch {}
  };

  const hide = () => {
    if (pulseTimer !== null) {
      clearInterval(pulseTimer);
      pulseTimer = null;
    }
    if (visible && canUseWidget && activeTurnActivityToken === token) {
      try {
        ctx.ui.setWidget(TURN_ACTIVITY_WIDGET_KEY, undefined);
      } catch {}
    }
    visible = false;
    if (didSetWorking && canSetWorking && activeTurnActivityToken === token) {
      try {
        ctx.ui.setWorkingMessage();
      } catch {}
    }
    didSetWorking = false;
    lastWorkingText = null;
  };

  const show = () => {
    if (stopped || visible || activeTurnActivityToken !== token) return;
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
                if (pulseTimer !== null) {
                  clearInterval(pulseTimer);
                  pulseTimer = null;
                }
              });
              return hostTui.tui.jsx("text", {
                spans: () =>
                  buildTurnActivitySpans({
                    frameIndex: tick(),
                    phase,
                    silentSinceMs,
                    elapsedAfterMs,
                    warnAfterMs,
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
            silentSinceMs,
            elapsedAfterMs,
            warnAfterMs,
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
    if (delayTimer !== null) {
      clearTimeout(delayTimer);
      delayTimer = null;
    }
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
    noteActivity(nextPhase) {
      if (stopped) return;
      if (nextPhase) phase = nextPhase;
      silentSinceMs = Date.now();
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

export function renderNanoBananaImageNode(
  { prompt = "", savedPaths = [], images = [], rawText = "", showHeader = true },
  hostTui
) {
  if (!hostTui?.tui?.jsx) return undefined;
  const { jsx } = hostTui.tui;
  const specs = collectInlineImageSpecs({ savedPaths, images }, hostTui);
  const specsByPath = new Map();
  const orphanSpecs = [];
  for (const spec of specs) {
    if (spec.path) specsByPath.set(spec.path, spec);
    else orphanSpecs.push(spec);
  }

  const children = [];
  if (showHeader) {
    const headerSpans = [{ t: "Antigravity Nano Banana", s: "accent strong" }];
    const snippet = formatPromptSnippet(prompt, 72);
    if (snippet) {
      headerSpans.push({ t: " · ", s: "dim" }, { t: snippet, s: "muted" });
    }
    children.push(jsx("text", { spans: headerSpans }));
  }

  const paths = Array.isArray(savedPaths) ? savedPaths : [];
  for (const p of paths) {
    const spec = specsByPath.get(p);
    if (spec) {
      children.push(
        jsx("image", {
          blob: spec.blobId,
          w: spec.width,
          h: spec.height,
          max: { w: "60ch", h: "24em" },
          alt: spec.alt,
        })
      );
      children.push(jsx("text", { spans: [{ t: p, s: "dim" }] }));
    } else {
      children.push(jsx("text", { spans: [{ t: p, s: "muted" }] }));
    }
  }

  for (const spec of orphanSpecs) {
    children.push(
      jsx("image", {
        blob: spec.blobId,
        w: spec.width,
        h: spec.height,
        max: { w: "60ch", h: "24em" },
        alt: spec.alt,
      })
    );
  }

  if (paths.length === 0 && orphanSpecs.length === 0) {
    children.push(
      jsx("text", {
        spans: [{ t: rawText || "Image generation finished.", s: "text" }],
      })
    );
  }

  return jsx("col", { gap: 1, children });
}

export async function handleAgyrsImageCommand(rawPrompt, { bridge, ctx, pi, notify, cwd, hostTui }) {
  let prompt = String(rawPrompt || "").trim();
  if (!prompt) {
    if (ctx && ctx.hasUI !== false && typeof ctx.ui?.input === "function") {
      const entered = await ctx.ui.input(
        "Antigravity Nano Banana — Image Prompt",
        "Describe the image to generate or edit..."
      );
      if (entered === undefined) return;
      prompt = entered.trim();
    }
    if (!prompt) {
      notify("Usage: /agyrs image <prompt>");
      return;
    }
  }

  const stopLoading = startImageLoadingIndicator(ctx, { hostTui, prompt });
  let res;
  try {
    res = await bridge.request("generate_image", {
      params: { prompt, cwd },
    });
  } finally {
    stopLoading();
  }

  const paths = Array.isArray(res?.savedPaths) ? res.savedPaths : [];
  const fallbackText = paths.length
    ? `Nano Banana saved:\n${paths.join("\n")}`
    : res?.rawText || "Image generation finished.";

  const canRenderCustomMessage = Boolean(
    paths.length > 0 &&
      hostTui?.tui?.jsx &&
      hostTui?.blobs?.registerBlob &&
      typeof pi?.sendMessage === "function" &&
      ctx?.hasUI !== false &&
      ctx?.mode !== "print"
  );

  if (canRenderCustomMessage) {
    // Pre-register inline blobs now so the message renderer paints immediately without re-decoding.
    const specs = collectInlineImageSpecs(
      { savedPaths: paths, images: Array.isArray(res?.images) ? res.images : [] },
      hostTui
    );
    const imageMeta = specs.map((s) => ({
      path: s.path,
      mimeType: s.mimeType,
      width: s.width,
      height: s.height,
    }));
    pi.sendMessage({
      customType: IMAGE_MESSAGE_TYPE,
      content: fallbackText,
      display: true,
      excludeFromContext: true,
      details: {
        prompt,
        savedPaths: paths,
        imageMeta,
        rawText: res?.rawText || "",
      },
    });
    return;
  }

  notify(fallbackText);
}

export function formatImageToolResult(res, options = {}) {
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
  const details = { savedPaths: paths };
  if (options?.prompt) details.prompt = options.prompt;
  if (res?.rawText) details.rawText = res.rawText;
  return {
    content,
    details,
  };
}

export function formatAccountSwitchNotice(ev) {
  if (!ev) return "";
  const from = ev.from || "unknown";
  const to = ev.to || "unknown";
  if (ev.automatic) {
    const reason = ev.reason || "error";
    const cd = ev.cooldownSecs ? `; ${from} cooling down ${ev.cooldownSecs}s` : "";
    return `[agyrs-omp] Auto-failover: switched account ${from} -> ${to} (${reason}${cd})`;
  }
  return `Switched Antigravity account: ${from} -> ${to}`;
}

export function formatAccountList(data) {
  const accounts = Array.isArray(data?.accounts) ? data.accounts : [];
  const header = `Antigravity Accounts (active: ${data?.activeAccount || "default"} | auto-failover: ${
    data?.autoFailover === false ? "off" : "on"
  }, cooldown: ${data?.failoverCooldownSecs ?? 300}s)`;
  const lines = [header];
  for (const a of accounts) {
    const marker = a.active ? "*" : " ";
    const email = a.email || (a.signedIn === false ? "(not signed in)" : "(unknown email)");
    const tags = [];
    if (a.signedIn === true) tags.push("signed in");
    else if (a.signedIn === false) tags.push("signed out");
    if (a.tierName) tags.push(a.tierName);
    if (!a.isolatedHome) tags.push("system");
    if (a.disabled) tags.push("disabled");
    if (a.health?.inCooldown && a.health?.cooldownRemainingSecs > 0) {
      const reason = a.health.lastReason ? `: ${a.health.lastReason}` : "";
      tags.push(`cooldown ${a.health.cooldownRemainingSecs}s${reason}`);
    }
    const tagStr = tags.length ? `  [${tags.join(", ")}]` : "";
    lines.push(`${marker} ${a.id}  ${email}${tagStr}`);
    if (Array.isArray(a.usage) && a.usage.length > 0) {
      for (const u of a.usage) {
        const reset = u.resetsAt ? ` (resets ${u.resetsAt})` : "";
        lines.push(`    - ${u.modelGroup} / ${u.window}: ${u.remaining}${reset}`);
      }
    } else if (a.usageError) {
      lines.push(`    - usage: ${a.usageError}`);
    }
  }
  return lines.join("\n");
}

function formatRelativeReset(resetsAtMs, now) {
  if (!Number.isFinite(resetsAtMs)) return null;
  const diffMs = resetsAtMs - now;
  if (diffMs <= 0) return null;
  const totalMins = Math.floor(diffMs / 60_000);
  if (totalMins < 1) return "<1m";
  const days = Math.floor(totalMins / (60 * 24));
  const hours = Math.floor((totalMins % (60 * 24)) / 60);
  const mins = totalMins % 60;
  if (days > 0) return hours > 0 ? `${days}d${hours}h` : `${days}d`;
  if (hours > 0) return mins > 0 ? `${hours}h${mins}m` : `${hours}h`;
  return `${mins}m`;
}

function usageGroupSortOrder(groupLabel) {
  const lower = String(groupLabel || "").toLowerCase();
  if (lower === "gemini") return 0;
  if (lower === "claude/gpt") return 1;
  return 2;
}

function compareUsageBuckets(a, b) {
  const ga = usageGroupSortOrder(a.groupLabel);
  const gb = usageGroupSortOrder(b.groupLabel);
  if (ga !== gb) return ga - gb;
  if (a.groupLabel !== b.groupLabel) return a.groupLabel.localeCompare(b.groupLabel);
  if (a.win.sortOrder !== b.win.sortOrder) return a.win.sortOrder - b.win.sortOrder;
  return a.win.label.localeCompare(b.win.label);
}

export function formatAccountUsage(data, now = Date.now()) {
  const accounts = Array.isArray(data?.accounts) ? data.accounts : [];
  const orderedAccounts = [...accounts].sort((a, b) => Number(Boolean(b.active)) - Number(Boolean(a.active)));
  const headerParts = [`active: ${data?.activeAccount || "default"}`];
  if (orderedAccounts.length > 1) {
    headerParts.push(`${orderedAccounts.length} accounts`);
    if (data?.autoFailover === false) headerParts.push("auto-failover: off");
  }
  const lines = [`Antigravity Quota Usage (${headerParts.join(" · ")})`];
  for (const a of orderedAccounts) {
    const marker = a.active ? "*" : " ";
    const email = a.email ? ` (${a.email})` : "";
    const disabledTag = a.disabled ? " [disabled]" : "";
    lines.push(`${marker} ${a.id}${email}${disabledTag}`);
    if (Array.isArray(a.usage) && a.usage.length > 0) {
      const normalized = a.usage.map((u) => {
        const groupLabel = normalizeUsageGroupLabel(u.modelGroup);
        const win = normalizeUsageWindow(u.window);
        const parsedReset = u.resetsAt ? Date.parse(u.resetsAt) : Number.NaN;
        const rel = formatRelativeReset(parsedReset, now);
        return {
          groupLabel,
          win,
          label: `${groupLabel} ${win.label}`,
          remaining: String(u.remaining ?? "").trim(),
          resetText: rel ? `resets in ${rel}` : u.resetsAt ? `resets ${u.resetsAt}` : "",
        };
      });
      normalized.sort(compareUsageBuckets);
      const labelWidth = Math.max(13, ...normalized.map((r) => r.label.length));
      for (const r of normalized) {
        const pct = r.remaining.padStart(4);
        const reset = r.resetText ? `  ${r.resetText}` : "";
        lines.push(`    ${r.label.padEnd(labelWidth)}  ${pct}${reset}`);
      }
    } else if (a.error) {
      lines.push(`    ${a.error}`);
    } else {
      lines.push("    (no quota rows returned)");
    }
  }
  return lines.join("\n");
}

function slugifyUsageKey(raw) {
  return String(raw || "")
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

function normalizeUsageGroupLabel(rawGroup) {
  const trimmed = String(rawGroup || "").trim();
  const lower = trimmed.toLowerCase();
  if (lower === "gemini models" || lower === "gemini") return "Gemini";
  if (lower === "claude and gpt models") return "Claude/GPT";
  return trimmed.replace(/\s+models$/i, "") || "Antigravity";
}

function normalizeUsageWindow(rawWindow) {
  const trimmed = String(rawWindow || "").trim();
  const lower = trimmed.toLowerCase();
  if (lower.includes("five hour") || lower.includes("5 hour") || lower.includes("5-hour") || lower === "5h") {
    return { id: "5h", label: "5h", durationMs: 5 * 60 * 60 * 1000, sortOrder: 0 };
  }
  if (lower.includes("weekly") || lower.includes("week") || lower === "7d") {
    return { id: "7d", label: "7d", durationMs: 7 * 24 * 60 * 60 * 1000, sortOrder: 1 };
  }
  if (lower.includes("daily") || lower.includes("day") || lower === "24h") {
    return { id: "24h", label: "24h", durationMs: 24 * 60 * 60 * 1000, sortOrder: 2 };
  }
  const clean = trimmed.replace(/\s*limit\s*remaining$/i, "").trim() || "Quota";
  return { id: slugifyUsageKey(clean) || "quota", label: clean, durationMs: undefined, sortOrder: 3 };
}

function parseRemainingPercent(raw) {
  const m = String(raw ?? "").match(/(\d+(?:\.\d+)?)\s*%/);
  if (!m) return null;
  const val = Number(m[1]);
  if (!Number.isFinite(val)) return null;
  return Math.min(100, Math.max(0, val));
}

function usageLimitStatus(usedFraction) {
  return usedFraction >= 1 ? "exhausted" : usedFraction >= 0.9 ? "warning" : "ok";
}

function aggregateLimitStatus(statuses) {
  if (statuses.length === 0) return "unknown";
  if (statuses.every((s) => s === "exhausted")) return "exhausted";
  if (statuses.some((s) => s === "warning" || s === "exhausted")) return "warning";
  return "ok";
}

function formatCompactPercent(remaining) {
  const rounded = Math.round(remaining * 10) / 10;
  return Number.isInteger(rounded) ? `${rounded}%` : `${rounded.toFixed(1)}%`;
}

/**
 * Convert Rust `account_usage` IPC output into OMP's native `UsageReport` format
 * for `/usage` and OMP's usage dashboard.
 *
 * OMP's overview card caps each provider at 4 bars (`u3 = 4`) and stacks labels
 * above bars when labels are wide. When multiple accounts are signed in, we pool
 * matching `(modelGroup, window)` buckets across enabled accounts into 4 concise
 * overview bars (matching OMP's native multi-account aggregation) and attach the
 * per-account breakdown in `notes` for OMP's Details view (`Enter` / `d`).
 */
export function buildOmpUsageReport(data, now = Date.now()) {
  const accounts = Array.isArray(data?.accounts) ? data.accounts : [];
  if (accounts.length === 0) return null;

  const orderedAccounts = [...accounts].sort((a, b) => Number(Boolean(b.active)) - Number(Boolean(a.active)));
  const accountsWithRows = orderedAccounts.filter((a) => Array.isArray(a.usage) && a.usage.length > 0);
  if (accountsWithRows.length === 0) return null;

  const autoFailover = data?.autoFailover !== false;
  const enabledWithRows = accountsWithRows.filter((a) => !a.disabled);
  const activeWithRows = accountsWithRows.find((a) => a.active);
  const pooledAccounts = !autoFailover
    ? [activeWithRows || enabledWithRows[0] || accountsWithRows[0]]
    : enabledWithRows.length > 0
      ? enabledWithRows
      : accountsWithRows;
  const disabledCount = orderedAccounts.filter((a) => Boolean(a.disabled)).length;
  const errorAccounts = orderedAccounts.filter((a) => !a.disabled && (!Array.isArray(a.usage) || a.usage.length === 0) && a.error);
  const multiAccount = pooledAccounts.length > 1;

  const buckets = new Map();
  for (const acct of pooledAccounts) {
    for (const row of acct.usage) {
      const remaining = parseRemainingPercent(row.remaining);
      if (remaining === null) continue;
      const used = Math.round(Math.max(0, 100 - remaining) * 100) / 100;
      const usedFraction = Math.min(1, Math.max(0, used / 100));
      const remainingFraction = Math.min(1, Math.max(0, remaining / 100));
      const groupLabel = normalizeUsageGroupLabel(row.modelGroup);
      const win = normalizeUsageWindow(row.window);
      const parsedReset = row.resetsAt ? Date.parse(row.resetsAt) : Number.NaN;
      const resetsAt = Number.isFinite(parsedReset) && parsedReset > 0 ? parsedReset : undefined;
      const groupSlug = slugifyUsageKey(groupLabel) || "quota";
      const key = `${groupSlug}:${win.id}`;

      let bucket = buckets.get(key);
      if (!bucket) {
        bucket = { key, groupSlug, groupLabel, win, entries: [] };
        buckets.set(key, bucket);
      }
      bucket.entries.push({
        acct,
        remaining,
        used,
        usedFraction,
        remainingFraction,
        resetsAt,
        status: usageLimitStatus(usedFraction),
      });
    }
  }

  const orderedBuckets = [...buckets.values()].sort(compareUsageBuckets);
  if (orderedBuckets.length === 0) return null;

  const activeAcct = pooledAccounts.find((a) => a.active) || pooledAccounts[0];
  const limits = [];

  for (const bucket of orderedBuckets) {
    const { entries, groupSlug, groupLabel, win } = bucket;
    const label = `${groupLabel} ${win.label}`;
    const windowSlug = `${groupSlug}-${win.id}`;

    if (!multiAccount) {
      const entry = entries[0];
      const windowId = `${entry.acct.id}:${groupSlug}:${win.id}`;
      limits.push({
        id: `${PROVIDER_ID}:${windowId}`,
        label,
        scope: {
          provider: PROVIDER_ID,
          accountId: entry.acct.id,
          windowId,
          shared: Boolean(entry.acct.active),
        },
        window: {
          id: windowSlug,
          label,
          ...(win.durationMs ? { durationMs: win.durationMs } : {}),
          ...(entry.resetsAt !== undefined ? { resetsAt: entry.resetsAt } : {}),
        },
        amount: {
          used: entry.used,
          limit: 100,
          remaining: entry.remaining,
          usedFraction: entry.usedFraction,
          remainingFraction: entry.remainingFraction,
          unit: "percent",
        },
        status: entry.status,
      });
      continue;
    }

    const avgRemaining = Math.round((entries.reduce((sum, e) => sum + e.remaining, 0) / entries.length) * 100) / 100;
    const avgUsed = Math.round(Math.max(0, 100 - avgRemaining) * 100) / 100;
    const avgUsedFraction = Math.min(1, Math.max(0, avgUsed / 100));
    const avgRemainingFraction = Math.min(1, Math.max(0, avgRemaining / 100));
    const status = aggregateLimitStatus(entries.map((e) => e.status));

    const futureResets = entries.map((e) => e.resetsAt).filter((r) => r !== undefined && r > now);
    let resetsAt;
    if (status === "exhausted") {
      resetsAt = futureResets.length > 0 ? Math.min(...futureResets) : undefined;
    } else {
      let heaviest = entries[0];
      for (const e of entries) {
        if (e.usedFraction > heaviest.usedFraction) {
          heaviest = e;
        }
      }
      resetsAt =
        heaviest.resetsAt !== undefined && heaviest.resetsAt > now
          ? heaviest.resetsAt
          : futureResets.length > 0
            ? Math.min(...futureResets)
            : heaviest.resetsAt;
    }

    const perAccountNotes = entries.map((e) => {
      const tag = e.acct.active ? `${e.acct.id}*` : e.acct.id;
      const pct = formatCompactPercent(e.remaining);
      const rel = formatRelativeReset(e.resetsAt, now);
      return rel ? `${tag}: ${pct} (${rel})` : `${tag}: ${pct}`;
    });

    const windowId = `pooled:${groupSlug}:${win.id}`;
    limits.push({
      id: `${PROVIDER_ID}:${windowId}`,
      label,
      scope: {
        provider: PROVIDER_ID,
        ...(activeAcct?.id ? { accountId: activeAcct.id } : {}),
        windowId,
        shared: true,
      },
      window: {
        id: windowSlug,
        label,
        ...(win.durationMs ? { durationMs: win.durationMs } : {}),
        ...(resetsAt !== undefined ? { resetsAt } : {}),
      },
      amount: {
        used: avgUsed,
        limit: 100,
        remaining: avgRemaining,
        usedFraction: avgUsedFraction,
        remainingFraction: avgRemainingFraction,
        unit: "percent",
      },
      status,
      notes: perAccountNotes,
    });
  }

  const reportNotes = [];
  if (multiAccount) {
    const activeLabel = activeAcct?.id || "default";
    const suffix = disabledCount > 0 ? `, ${disabledCount} disabled` : "";
    reportNotes.push(`${pooledAccounts.length} accounts pooled (active: ${activeLabel}${suffix})`);
  } else if (!autoFailover && orderedAccounts.length > 1) {
    const activeLabel = activeAcct?.id || "default";
    const otherCount = orderedAccounts.length - 1;
    reportNotes.push(`auto-failover off (active: ${activeLabel}; ${otherCount} standby)`);
  } else if (disabledCount > 0) {
    reportNotes.push(`${disabledCount} account${disabledCount === 1 ? "" : "s"} disabled`);
  }
  for (const errAcct of errorAccounts) {
    if (!autoFailover && errAcct.id !== activeAcct?.id) continue;
    reportNotes.push(`${errAcct.id}: ${errAcct.error}`);
  }

  const metadata = {
    ...(activeAcct?.email ? { email: activeAcct.email } : {}),
    ...(activeAcct?.id ? { accountId: activeAcct.id } : {}),
    ...(multiAccount ? { orgName: `${pooledAccounts.length} accounts pooled` } : {}),
  };

  return {
    provider: PROVIDER_ID,
    fetchedAt: now,
    limits,
    ...(reportNotes.length > 0 ? { notes: reportNotes } : {}),
    ...(Object.keys(metadata).length > 0 ? { metadata } : {}),
    raw: data,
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

export function isSubagentContext(ctx) {
  const agent = ctx?.agent;
  if (!agent || typeof agent !== "object") return false;
  if (typeof agent.kind === "string" && agent.kind !== "main") return true;
  if (typeof agent.depth === "number" && agent.depth > 0) return true;
  if (agent.parentId) return true;
  return false;
}

function getContextSessionId(ctx) {
  try {
    const sid = ctx?.sessionManager?.getSessionId?.();
    if (typeof sid === "string" && sid.length > 0) return sid;
  } catch {}
  return null;
}

function getContextAgentKey(ctx) {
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
  trackedSessionIds,
  sessionIpcCache,
  subagentSessionIds = new Set(),
  getLatestCtx,
  setLatestCtx,
  defaultCwd,
  onWarmupResult,
  onForegroundStop,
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
      if (activeProvider === PROVIDER_ID) {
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

export default async function agyrsOmpExtension(pi) {
  const hostTui = await loadHostTui();
  let latestCtx = null;
  const trackedSessionIds = new Set();
  const subagentSessionIds = new Set();
  let activeTurnActivity = NOOP_TURN_ACTIVITY;
  let turnCounter = 0;
  // Per-session IPC delta cache: avoids re-serializing unchanged 1 MB tool schemas every turn.
  const sessionIpcCache = new Map();
  let permissionQueue = Promise.resolve();

  const stopActiveTurnActivity = () => {
    activeTurnActivity.stop();
    activeTurnActivity = NOOP_TURN_ACTIVITY;
  };

  const bridge = new RustBridgeClient(
    (msg) => {
      if (msg.event === "permission_request") {
        permissionQueue = permissionQueue
          .then(async () => {
            let allowed = false;
            const hasConfirmUi = Boolean(
              latestCtx && latestCtx.hasUI !== false && typeof latestCtx.ui?.confirm === "function"
            );
            if (hasConfirmUi) {
              try {
                const summary = (msg.summary || "").slice(0, 400);
                allowed = Boolean(await latestCtx.ui.confirm(msg.title || msg.toolName, summary));
              } catch {
                allowed = false;
              }
            } else {
              const label = msg.title || msg.toolName || "tool";
              const notice = `[agyrs-omp] Denied permission request '${label}': no interactive UI available.`;
              if (latestCtx?.ui?.notify) {
                latestCtx.ui.notify(notice);
              } else if (pi.logger?.warn) {
                pi.logger.warn(notice);
              } else {
                console.error(notice);
              }
            }
            bridge.notify("permission_reply", { permissionId: msg.permissionId, allowed });
          })
          .catch(() => {});
      } else if (msg.event === "account_switched") {
        sessionIpcCache.clear();
        invalidateOmpUsageCache();
        if (msg.automatic) {
          const notice = formatAccountSwitchNotice(msg);
          if (latestCtx?.ui?.notify) {
            latestCtx.ui.notify(notice);
          } else {
            pi.logger?.info?.(notice);
          }
        }
      }
    },
    () => {
      stopActiveTurnActivity();
      sessionIpcCache.clear();
      trackedSessionIds.clear();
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

    let turnActivity = NOOP_TURN_ACTIVITY;

    const cleanup = () => {
      turnActivity.stop();
      if (activeTurnActivity === turnActivity) {
        activeTurnActivity = NOOP_TURN_ACTIVITY;
      }
      turnActivity = NOOP_TURN_ACTIVITY;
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

    const deadlineRemMs = resolveDeadlineMs(options.deadline);
    if (abortSignals.some((s) => s.aborted) || deadlineRemMs === 0) {
      queueMicrotask(() => {
        partial.stopReason = "aborted";
        partial.errorMessage = deadlineRemMs === 0 ? "Deadline exceeded" : "Aborted";
        const snap = snapshotPartial(partial);
        stream.push({ type: "error", reason: "aborted", error: snap });
        stream.end(snap);
      });
      return stream;
    }

    const hasExplicitSession = Boolean(options.sessionId);
    const sessionId = hasExplicitSession
      ? options.sessionId
      : `ephemeral_${Date.now()}_${turnCounter}`;
    if (hasExplicitSession) {
      trackedSessionIds.add(sessionId);
    }

    const mainSid = getContextSessionId(latestCtx);
    const isForegroundTurn = Boolean(
      hasExplicitSession &&
        latestCtx &&
        latestCtx.hasUI !== false &&
        !subagentSessionIds.has(sessionId) &&
        (!mainSid || sessionId === mainSid)
    );
    if (isForegroundTurn) {
      stopActiveTurnActivity();
      turnActivity = startTurnActivityMonitor(latestCtx, { hostTui });
      activeTurnActivity = turnActivity;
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
          turnActivity.noteActivity("post_stream");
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
            partial: snapshotPartial(partial),
          });
          partial.content[idx] = tc;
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
          // Only fall back to `ttft = elapsed` for empty turns; for buffered tool-only turns
          // leave `ttft` unset so OMP computes `usage.output / duration` instead of dividing by ~0ms.
          if (partial.ttft === undefined && partial.content.length === 0) {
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
          if (!hasExplicitSession && finalMsg.stopReason !== "toolUse") {
            bridge.notify("close_session", { sessionId });
          }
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
          sessionIpcCache.set(sessionId, { toolsSig, toolsRef: rawTools, sysSig });
        }
      })
      .catch((err) => {
        if (finished) return;
        finished = true;
        partial.stopReason = "error";
        partial.errorMessage = String(err?.message || err);
        const errMsg = snapshotPartial(partial);
        stream.push({ type: "error", reason: "error", error: errMsg });
        stream.end(errMsg);
        cleanup();
        if (!hasExplicitSession) {
          bridge.notify("close_session", { sessionId });
        }
      });

    return stream;
  }

  function createUsageProvider() {
    return {
      id: PROVIDER_ID,
      cacheVersion: 4,
      // Omit `minRefreshIntervalMs`: OMP's `clearReports()` skips invalidating providers
      // that declare `minRefreshIntervalMs`, which would keep `/usage` stale after toggling
      // accounts or failover even when pressing `r`.
      retainLastGoodOnFailure: true,
      supports(params) {
        return params?.provider === PROVIDER_ID;
      },
      async fetchUsage(params, ctx) {
        if (params?.provider !== PROVIDER_ID) return null;
        try {
          const data = await bridge.request("account_usage", {});
          return buildOmpUsageReport(data, Date.now());
        } catch (err) {
          ctx?.logger?.debug?.("Antigravity ACP usage fetch failed", {
            provider: PROVIDER_ID,
            error: String(err?.message || err),
          });
          return null;
        }
      },
    };
  }

  let registeredModels = [];

  function registerWithModels(models) {
    registeredModels = Array.isArray(models) ? models : registeredModels;
    pi.registerProvider(PROVIDER_ID, {
      api: CUSTOM_API_ID,
      baseUrl: "http://127.0.0.1:1",
      apiKey: "antigravity-acp",
      models: registeredModels,
      streamSimple,
      usage: createUsageProvider(),
    });
  }

  function invalidateOmpUsageCache(ctx, { skipReregister = false } = {}) {
    if (!skipReregister) {
      try {
        // Re-registering with a fresh `usage` object triggers OMP's
        // `authStorage.usage.setProvider` -> `cache.invalidateForProvider(PROVIDER_ID)`
        // so `/usage` reflects account/failover changes immediately without waiting for TTL.
        if (registeredModels.length > 0 && typeof pi.registerProvider === "function") {
          registerWithModels(registeredModels);
        }
      } catch {}
    }
    try {
      const targetCtx = ctx || latestCtx;
      targetCtx?.modelRegistry?.authStorage?.usage?.invalidate?.(PROVIDER_ID)?.catch?.(() => {});
    } catch {}
  }

  function handleAuthOrPoolChanged(ctx, { modelsRefreshed = false } = {}) {
    sessionIpcCache.clear();
    invalidateOmpUsageCache(ctx, { skipReregister: modelsRefreshed });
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

  if (typeof pi.registerMessageRenderer === "function") {
    pi.registerMessageRenderer(IMAGE_MESSAGE_TYPE, (message) => {
      const details = message?.details || {};
      return renderNanoBananaImageNode(
        {
          prompt: details.prompt || "",
          savedPaths: Array.isArray(details.savedPaths) ? details.savedPaths : [],
          rawText: details.rawText || (typeof message?.content === "string" ? message.content : ""),
          showHeader: true,
        },
        hostTui
      );
    });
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
      renderCall(args) {
        if (!hostTui?.tui?.jsx) return undefined;
        const spans = [{ t: "Antigravity Nano Banana", s: "toolTitle strong" }];
        const snippet = formatPromptSnippet(args?.prompt, 64);
        if (snippet) spans.push({ t: " ", s: "text" }, { t: snippet, s: "muted" });
        if (args?.aspect_ratio) spans.push({ t: ` [${args.aspect_ratio}]`, s: "dim" });
        return hostTui.tui.jsx("text", { spans });
      },
      renderResult(result, options) {
        if (!hostTui?.tui?.jsx) return undefined;
        if (result?.isError) return undefined;
        const details = result?.details || {};
        if (options?.isPartial || details.status === "generating") {
          return hostTui.tui.jsx("text", {
            spans: buildPulsingStatusSpans({
              frameIndex: options?.spinnerFrame ?? 0,
              label: "Generating image with Antigravity Nano Banana…",
              prompt: details.prompt,
              startedAt: details.startedAt,
            }),
          });
        }
        const contentImages = Array.isArray(result?.content)
          ? result.content
              .filter((p) => p?.type === "image" && p.data && p.mimeType)
              .map((p, idx) => ({
                data: p.data,
                mimeType: p.mimeType,
                path: Array.isArray(details.savedPaths) ? details.savedPaths[idx] || "" : "",
              }))
          : [];
        return renderNanoBananaImageNode(
          {
            prompt: details.prompt || "",
            savedPaths: Array.isArray(details.savedPaths) ? details.savedPaths : [],
            images: contentImages,
            rawText: details.rawText || "",
            showHeader: false,
          },
          hostTui
        );
      },
      async execute(_toolCallId, params, signal, onUpdate, ctx) {
        const cwd = ctx?.cwd || pi.cwd || process.cwd();
        const turnId = `img_${Date.now()}_${++turnCounter}`;
        const onAbort = () => bridge.notify("cancel_turn", { turnId });
        if (signal) {
          if (signal.aborted) {
            throw new Error("Image generation aborted");
          }
          signal.addEventListener("abort", onAbort, { once: true });
        }
        const startedAt = Date.now();
        onUpdate?.({
          content: [{ type: "text", text: "Generating image with Antigravity Nano Banana…" }],
          details: {
            status: "generating",
            prompt: params.prompt,
            startedAt,
          },
        });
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
          // Pre-warm blob cache from inline bytes before renderResult runs.
          if (hostTui) {
            collectInlineImageSpecs(
              {
                savedPaths: Array.isArray(res?.savedPaths) ? res.savedPaths : [],
                images: Array.isArray(res?.images) ? res.images : [],
              },
              hostTui
            );
          }
          return formatImageToolResult(res, { prompt: params.prompt });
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

  // Slash command: /agyrs <doctor|account|models|mode|image|update|login|logout>
  if (typeof pi.registerCommand === "function") {
    pi.registerCommand("agyrs", {
      description:
        "Manage Antigravity ACP Rust bridge (doctor|account|models|mode|image|update|login|logout)",
      getArgumentCompletions(prefix) {
        return getAgyrsArgumentCompletions(prefix);
      },
      async handler(args, ctx) {
        latestCtx = ctx || latestCtx;
        const notify = (msg) => {
          if (ctx?.ui?.notify) ctx.ui.notify(msg);
          else console.error(msg);
        };
        const commandCwd = ctx?.cwd || pi.cwd || process.cwd();
        const runRefreshModels = async () => {
          const mres = await bridge.request("refresh_models", { cwd: commandCwd });
          if (Array.isArray(mres?.models) && mres.models.length > 0) {
            registerWithModels(mres.models);
          }
          return mres;
        };
        const raw = String(args || "").trim();
        const parts = raw ? raw.split(/\s+/) : ["doctor"];
        const sub = parts[0].toLowerCase();

        try {
          if (sub === "doctor" || sub === "status") {
            const report = await bridge.request("doctor", { cwd: commandCwd });
            const acctEmail = report.activeAccountEmail ? ` (${report.activeAccountEmail})` : "";
            const lines = [
              `agyrs-omp OK (${report.agentInfo?.name || "Antigravity ACP"} v${report.agentInfo?.version || "?"})`,
              `Account: ${report.activeAccount || "default"}${acctEmail} | Pool: ${report.enabledAccountCount ?? 1}/${report.accountCount ?? 1} | Auto-failover: ${report.autoFailover === false ? "off" : "on"}`,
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
          } else if (sub === "account" || sub === "accounts" || sub === "acc") {
            await handleAgyrsAccountCommand(parts, {
              bridge,
              ctx,
              notify,
              onAuthChanged: (opts) => handleAuthOrPoolChanged(ctx, opts),
              refreshModels: runRefreshModels,
            });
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
            const res = await bridge.request("refresh_models", { cwd: commandCwd });
            if (Array.isArray(res?.models) && res.models.length > 0) {
              registerWithModels(res.models);
            }
            notify(`Refreshed ${res.count} Antigravity ACP models (tier: ${res.tierName || "unknown"}).`);
          } else if (sub === "mode") {
            await handleAgyrsModeCommand(parts, {
              bridge,
              ctx,
              notify,
              onConfigChanged: () => sessionIpcCache.clear(),
            });
          } else if (sub === "image") {
            await handleAgyrsImageCommand(raw.slice(sub.length).trim(), {
              bridge,
              ctx,
              pi,
              notify,
              cwd: commandCwd,
              hostTui,
            });
          } else if (sub === "login") {
            await handleAgyrsLoginCommand(parts, {
              bridge,
              ctx,
              notify,
              onAuthChanged: (opts) => handleAuthOrPoolChanged(ctx, opts),
              refreshModels: runRefreshModels,
            });
          } else if (sub === "logout") {
            await handleAgyrsLogoutCommand(parts, {
              bridge,
              ctx,
              notify,
              onAuthChanged: (opts) => handleAuthOrPoolChanged(ctx, opts),
            });
          } else {
            notify(
              "Commands: /agyrs doctor | /agyrs login [name|method] | /agyrs logout [name] [--keep] | /agyrs account <list|add|use|login|logout|remove|usage|enable|disable|failover> | /agyrs models | /agyrs mode <bridged|native-acp> [yolo|auto-edit|default] | /agyrs image <prompt> | /agyrs update [--check|--force]"
            );
          }
        } catch (err) {
          notify(`[agyrs-omp] Error: ${err?.message || err}`);
        }
      },
    });
  }

  let notifiedUpdate = false;
  const lifecycle = createSessionLifecycleHandlers({
    bridge,
    trackedSessionIds,
    sessionIpcCache,
    subagentSessionIds,
    getLatestCtx: () => latestCtx,
    setLatestCtx: (ctx) => {
      latestCtx = ctx;
    },
    defaultCwd: () => pi.cwd || process.cwd(),
    onForegroundStop: stopActiveTurnActivity,
    onWarmupResult: (res, ctx) => {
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
    },
  });

  // Track active UI context, pre-warm ACP when using Antigravity, and clean up sessions cleanly.
  if (typeof pi.on === "function") {
    pi.on("session_start", (event, ctx) => lifecycle.onSessionStart(event, ctx));
    pi.on("agent_start", (event, ctx) => lifecycle.onAgentStart(event, ctx));
    pi.on("session_switch", (event, ctx) => lifecycle.onSessionSwitch(event, ctx));
    pi.on("session_compact", (event, ctx) => lifecycle.onSessionCompact(event, ctx));
    pi.on("session_shutdown", (event, ctx) => lifecycle.onSessionShutdown(event, ctx));
  }
}
