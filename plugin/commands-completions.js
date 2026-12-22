import { loadConfiguredAccountsSync } from "./bridge.js";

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
  { name: "bridged", description: "Bridge OMP tools via loopback MCP + native ACP tools (default)" },
  { name: "native-acp", description: "Let agy acp run its own built-in tools" },
];

const AGYRS_PERMISSION_MODES = [
  { name: "yolo", description: "Auto-approve all tool permission requests (default)" },
  { name: "auto-edit", description: "Auto-approve reads & edits; ask for shell/destructive tools" },
  { name: "default", description: "Ask before approving native ACP tools" },
];

export const AGYRS_LOGIN_METHODS = [
  { name: "oauth-personal", description: "Interactive Google OAuth sign-in (default)" },
  { name: "gemini-api-key", description: "Authenticate with a Gemini API key" },
  { name: "agent-platform", description: "Authenticate via Google Agent Platform" },
];

export const KNOWN_LOGIN_METHODS = new Set(AGYRS_LOGIN_METHODS.map((m) => m.name));

const AGYRS_UPDATE_FLAGS = [
  { name: "--check", description: "Check for updates without installing" },
  { name: "--force", description: "Force reinstall even if already on the latest version" },
];

const AGYRS_FAILOVER_MODES = [
  { name: "on", description: "Enable automatic account failover" },
  { name: "off", description: "Disable automatic account failover" },
];

export const AGYRS_FAILOVER_COOLDOWNS = [
  { name: "60", description: "1 minute cooldown" },
  { name: "180", description: "3 minutes cooldown" },
  { name: "300", description: "5 minutes cooldown (default)" },
  { name: "600", description: "10 minutes cooldown" },
];

const NO_LOGIN_OPTION = {
  name: "--no-login",
  description: "Create account without launching sign-in",
};

const SUBCOMMAND_ALIASES = {
  accounts: "account",
  acc: "account",
};

const ACCOUNT_ACTION_ALIASES = {
  ls: "list",
  status: "list",
  switch: "use",
  rm: "remove",
  delete: "remove",
};

const FAILOVER_TOGGLE_TOKENS = new Set(["on", "off", "true", "false", "1", "0"]);
const TOOL_MODE_TOKENS = new Set(["bridged", "native-acp", "native"]);

export function formatAccountCompletionDescription(acct) {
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
  if (!candidates || candidates.length === 0) return null;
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

function addOptionsTail(extraTokens, includeNoLogin) {
  const lower = extraTokens.map((t) => t.toLowerCase());
  if (lower.includes("--no-login") || lower.some((t) => !t.startsWith("-"))) {
    return null;
  }
  return includeNoLogin ? [NO_LOGIN_OPTION, ...AGYRS_LOGIN_METHODS] : AGYRS_LOGIN_METHODS;
}

const ACCOUNT_ACTION_COMPLETERS = {
  list({ priorTokens }) {
    const used = new Set(priorTokens.slice(2).map((t) => t.toLowerCase()));
    if (used.has("--usage") || used.has("usage")) return null;
    return [{ name: "--usage", description: "Include live quota usage for each account" }];
  },
  add({ priorTokens }) {
    if (priorTokens.length === 2) return null;
    return addOptionsTail(priorTokens.slice(3), true);
  },
  use({ priorTokens, accountCandidates }) {
    return priorTokens.length === 2 ? accountCandidates((a) => !a.disabled) : null;
  },
  login({ priorTokens, accountCandidates }) {
    if (priorTokens.length === 2) return accountCandidates((a) => !a.disabled);
    return priorTokens.length === 3 ? AGYRS_LOGIN_METHODS : null;
  },
  logout({ priorTokens, accountCandidates }) {
    return priorTokens.length === 2 ? accountCandidates() : null;
  },
  usage({ priorTokens, accountCandidates }) {
    return priorTokens.length === 2 ? accountCandidates() : null;
  },
  remove({ priorTokens, accountCandidates }) {
    return priorTokens.length === 2 ? accountCandidates((a) => a.id !== "default") : null;
  },
  enable({ priorTokens, accountCandidates }) {
    return priorTokens.length === 2 ? accountCandidates((a) => a.disabled) : null;
  },
  disable({ priorTokens, accountCandidates }) {
    return priorTokens.length === 2 ? accountCandidates((a) => !a.disabled) : null;
  },
  failover({ priorTokens }) {
    if (priorTokens.length === 2) return AGYRS_FAILOVER_MODES;
    if (priorTokens.length === 3 && FAILOVER_TOGGLE_TOKENS.has(priorTokens[2].toLowerCase())) {
      return AGYRS_FAILOVER_COOLDOWNS;
    }
    return null;
  },
};

const SUBCOMMAND_COMPLETERS = {
  account(ctx) {
    const { priorTokens } = ctx;
    if (priorTokens.length === 1) return AGYRS_ACCOUNT_ACTIONS;
    const rawAction = priorTokens[1].toLowerCase();
    const action = ACCOUNT_ACTION_ALIASES[rawAction] || rawAction;
    return ACCOUNT_ACTION_COMPLETERS[action]?.(ctx) || null;
  },
  mode({ priorTokens }) {
    if (priorTokens.length === 1) return AGYRS_TOOL_MODES;
    if (priorTokens.length === 2 && TOOL_MODE_TOKENS.has(priorTokens[1].toLowerCase())) {
      return AGYRS_PERMISSION_MODES;
    }
    return null;
  },
  update({ priorTokens }) {
    const used = new Set(priorTokens.slice(1).map((t) => t.toLowerCase()));
    return AGYRS_UPDATE_FLAGS.filter((f) => {
      const bare = f.name.replace(/^--/, "");
      return !used.has(f.name) && !used.has(bare);
    });
  },
  login({ priorTokens, getAccounts }) {
    const accounts = getAccounts();
    if (priorTokens.length === 1) {
      return [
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
    }
    const firstArg = priorTokens[1].toLowerCase();
    if (KNOWN_LOGIN_METHODS.has(firstArg)) return null;
    if (firstArg === "add" || firstArg === "new") {
      return priorTokens.length === 2 ? null : addOptionsTail(priorTokens.slice(3), true);
    }
    const isExisting = accounts.some((a) => a.id.toLowerCase() === firstArg);
    return addOptionsTail(priorTokens.slice(2), !isExisting);
  },
  logout({ priorTokens, getAccounts }) {
    const accounts = getAccounts();
    const afterSub = priorTokens.slice(1);
    const hasKeep = afterSub.some((t) => t.toLowerCase() === "--keep");
    const targetToken = afterSub.find((t) => !t.startsWith("-"));

    if (!targetToken) {
      return accounts.map((a) => {
        const desc = formatAccountCompletionDescription(a);
        const actionHint =
          hasKeep || a.id === "default" || !a.isolatedHome ? "sign out" : "sign out & remove";
        return {
          name: a.id,
          description: desc ? `${desc} (${actionHint})` : actionHint,
        };
      });
    }
    if (!hasKeep) {
      const targetId = targetToken.toLowerCase();
      const acct = accounts.find((a) => a.id.toLowerCase() === targetId);
      const isIsolated = acct
        ? acct.id !== "default" && acct.isolatedHome !== false
        : targetId !== "default";
      if (isIsolated) {
        return [{ name: "--keep", description: "Sign out only without removing the isolated account" }];
      }
    }
    return null;
  },
};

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

  if (priorTokens.length === 0) {
    return buildCompletionItems(AGYRS_SUBCOMMANDS, current, "");
  }

  const rawSub = priorTokens[0].toLowerCase();
  const sub = SUBCOMMAND_ALIASES[rawSub] || rawSub;
  const completer = SUBCOMMAND_COMPLETERS[sub];
  if (!completer) return null;

  const getAccounts = () => {
    const loader =
      typeof options.getAccounts === "function" ? options.getAccounts : loadConfiguredAccountsSync;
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

  const candidates = completer({ priorTokens, getAccounts, accountCandidates });
  return buildCompletionItems(candidates, current, priorTokens.join(" "));
}
