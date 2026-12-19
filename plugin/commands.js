import { loadConfiguredAccountsSync, loadModeSnapshotSync } from "./bridge.js";
import { handleAgyrsImageCommand } from "./images.js";
import { formatAccountList, formatAccountUsage } from "./usage.js";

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

export const getAgyrsCommandCompletions = getAgyrsArgumentCompletions;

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

export function registerAgyrsCommand({
  pi,
  bridge,
  store,
  hostTui,
  registerWithModels,
  handleAuthOrPoolChanged,
}) {
  if (typeof pi.registerCommand !== "function") return;
  pi.registerCommand("agyrs", {
    description:
      "Manage Antigravity ACP Rust bridge (doctor|account|models|mode|image|update|login|logout)",
    getArgumentCompletions(prefix) {
      return getAgyrsArgumentCompletions(prefix);
    },
    async handler(args, ctx) {
      store.latestCtx = ctx || store.latestCtx;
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
            onConfigChanged: () => store.sessionIpcCache.clear(),
          });
        } else if (sub === "image") {
          await handleAgyrsImageCommand(raw.slice(sub.length).trim(), {
            bridge,
            ctx,
            pi,
            notify,
            cwd: commandCwd,
            hostTui,
            store,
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
