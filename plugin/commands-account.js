import { loadConfiguredAccountsSync } from "./bridge.js";
import {
  AGYRS_FAILOVER_COOLDOWNS,
  formatAccountCompletionDescription,
  KNOWN_LOGIN_METHODS,
} from "./commands-completions.js";
import { formatAccountList, formatAccountUsage } from "./usage.js";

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

async function syncModelsAfterAuth(refreshModels) {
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
  return { tierNote, modelsRefreshed };
}

async function pickAccount(ctx, notify, title, accounts, { actionHint, emptyMessage } = {}) {
  if (accounts.length === 0) {
    if (emptyMessage) notify(emptyMessage);
    return null;
  }
  const labelToAccount = new Map();
  const options = accounts.map((acct) => {
    const hint = typeof actionHint === "function" ? actionHint(acct) : actionHint;
    const label = formatAccountPickerLabel(acct, hint);
    labelToAccount.set(label, acct);
    return label;
  });
  const choice = await ctx.ui.select(title, options);
  if (!choice) return null;
  return labelToAccount.get(choice) || null;
}

function parseAddArgs(rawArgs) {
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
  return { noLogin, name, method };
}

function parseCooldownSecs(raw) {
  const trimmed = String(raw ?? "").trim();
  if (!/^\d+$/.test(trimmed)) return null;
  const parsed = Number.parseInt(trimmed, 10);
  if (!Number.isFinite(parsed) || parsed < 15 || parsed > 3600) return null;
  return parsed;
}

function formatAccountRemoveWarnings(res) {
  const warnings = [
    res?.logoutWarning ? `remote sign-out failed (${res.logoutWarning})` : null,
    res?.cleanupWarning ? `directory cleanup incomplete (${res.cleanupWarning})` : null,
  ].filter(Boolean);
  return warnings.length > 0 ? warnings.join("; ") : null;
}

async function runAddAccountFlow(deps, { name, noLogin = false, method = "oauth-personal" }) {
  const { bridge, notify, onAuthChanged, refreshModels } = deps;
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
    return;
  }
  const { tierNote, modelsRefreshed } = await syncModelsAfterAuth(refreshModels);
  onAuthChanged?.({ modelsRefreshed });
  const who = res.email ? ` as ${res.email}` : "";
  notify(`Added and authenticated Antigravity account '${res.account}'${who}${tierNote} (now active).`);
}

async function runRemoveAccountFlow(
  deps,
  { name, okPrefix = "Removed account", warnPrefix = "Removed account" }
) {
  const { bridge, notify, onAuthChanged } = deps;
  // Rust `remove_account` already signs out remotely, purges credentials, and removes the profile.
  const res = await bridge.request("account_remove", { name });
  onAuthChanged?.();
  const warningText = formatAccountRemoveWarnings(res);
  if (warningText) {
    notify(
      `${warnPrefix} '${res.removed}', with warning: ${warningText}. Active account: ${res.activeAccount}`
    );
  } else {
    notify(`${okPrefix} '${res.removed}'. Active account: ${res.activeAccount}`);
  }
}

export async function handleAgyrsLoginCommand(parts, deps) {
  const { bridge, ctx, notify, onAuthChanged, refreshModels } = deps;
  const accounts = await fetchAccountsForCommand(bridge);
  const canPrompt = Boolean(ctx && ctx.hasUI !== false && typeof ctx.ui?.select === "function");

  const runLoginExisting = async (account, method = "oauth-personal") => {
    notify(`Starting Antigravity sign-in${account ? ` for account '${account}'` : ""} (${method})...`);
    const res = await bridge.request("login", { ...(account ? { account } : {}), method });
    const { tierNote, modelsRefreshed } = await syncModelsAfterAuth(refreshModels);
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
      const label = formatAccountPickerLabel(acct, acct.email ? "re-authenticate" : "sign in");
      labelToAccount.set(label, acct);
      return label;
    });
    const options = enabledAccounts.some((a) => Boolean(a.email))
      ? [ADD_NEW_LABEL, ...existingLabels]
      : [...existingLabels, ADD_NEW_LABEL];

    const choice = await ctx.ui.select("Antigravity Login", options);
    if (!choice) return;
    if (choice === ADD_NEW_LABEL) {
      await runAddAccountFlow(deps, { name: null, noLogin: false, method: "oauth-personal" });
      return;
    }
    await runLoginExisting(labelToAccount.get(choice)?.id, "oauth-personal");
    return;
  }

  // Flag-only `/agyrs login --no-login` -> create a new isolated account without launching OAuth
  if (positional.length === 0) {
    if (noLogin) {
      await runAddAccountFlow(deps, { name: suggestNextAccountName(accounts), noLogin: true });
      return;
    }
    notify("Usage: /agyrs login [add] [name] [--no-login] [method]");
    return;
  }

  const arg1 = positional[0];
  const arg1Lower = arg1.toLowerCase();

  if (KNOWN_LOGIN_METHODS.has(arg1Lower)) {
    await runLoginExisting(undefined, arg1Lower);
    return;
  }

  if (arg1Lower === "add" || arg1Lower === "new") {
    const parsed = parseAddArgs(parts.slice(2));
    const name = parsed.name || (parsed.noLogin ? suggestNextAccountName(accounts) : null);
    await runAddAccountFlow(deps, { name, noLogin: parsed.noLogin, method: parsed.method });
    return;
  }

  const method = positional[1]?.toLowerCase() || "oauth-personal";
  const existing = accounts.find((a) => a.id.toLowerCase() === arg1Lower);
  if (existing) {
    await runLoginExisting(existing.id, method);
  } else {
    await runAddAccountFlow(deps, { name: arg1, noLogin, method });
  }
}

export async function handleAgyrsLogoutCommand(parts, deps) {
  const { bridge, ctx, notify, onAuthChanged } = deps;
  const accounts = await fetchAccountsForCommand(bridge);
  const canPrompt = Boolean(ctx && ctx.hasUI !== false && typeof ctx.ui?.select === "function");

  const runLogoutOrRemove = async (acct, targetName, { keep = false } = {}) => {
    const id = acct?.id || targetName;
    const isIsolated = acct
      ? acct.id !== "default" && acct.isolatedHome !== false
      : Boolean(id && id.toLowerCase() !== "default");

    if (isIsolated && !keep) {
      await runRemoveAccountFlow(deps, {
        name: id,
        okPrefix: "Signed out and removed Antigravity account",
        warnPrefix: "Removed Antigravity account",
      });
      return;
    }

    const res = await bridge.request("logout", id ? { account: id } : {});
    onAuthChanged?.();
    const warnings = Array.isArray(res?.warnings) ? res.warnings.filter(Boolean) : [];
    const targetLabel = res?.account || id || "default";
    if (warnings.length > 0) {
      notify(
        `Logged out of Antigravity account '${targetLabel}', with warning: ${warnings.join("; ")}.`
      );
    } else {
      notify(`Logged out of Antigravity account '${targetLabel}'.`);
    }
  };

  const keep = parts.includes("--keep");
  const targetArg = parts.slice(1).find((p) => !p.startsWith("-"));

  // No account specified: interactive picker (just like OMP's `/logout`)
  if (!targetArg) {
    if (!canPrompt) {
      await runLogoutOrRemove(null, undefined, { keep: true });
      return;
    }
    const picked = await pickAccount(ctx, notify, "Antigravity Logout", accounts, {
      actionHint: (acct) => {
        const isIsolated = acct.id !== "default" && acct.isolatedHome !== false;
        return isIsolated && !keep ? "sign out & remove" : "sign out";
      },
    });
    if (!picked) return;
    await runLogoutOrRemove(picked, picked.id, { keep });
    return;
  }

  const existing = accounts.find((a) => a.id.toLowerCase() === targetArg.toLowerCase()) || null;
  await runLogoutOrRemove(existing, targetArg, { keep });
}

export async function handleAgyrsAccountCommand(parts, deps) {
  const { bridge, ctx, notify, onAuthChanged, refreshModels } = deps;
  const canSelect = Boolean(ctx && ctx.hasUI !== false && typeof ctx.ui?.select === "function");
  const canInput = Boolean(ctx && ctx.hasUI !== false && typeof ctx.ui?.input === "function");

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
    const { noLogin, name: explicitName, method } = parseAddArgs(parts.slice(2));
    const name =
      explicitName ||
      (noLogin ? suggestNextAccountName(await fetchAccountsForCommand(bridge)) : null);
    await runAddAccountFlow(deps, { name, noLogin, method });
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
      const picked = await pickAccount(
        ctx,
        notify,
        "Switch Active Antigravity Account",
        accounts.filter((a) => !a.disabled),
        { emptyMessage: "No enabled Antigravity accounts available. Run /agyrs login to sign in." }
      );
      if (!picked) return;
      name = picked.id;
    }
    const res = await bridge.request("account_use", { name });
    const { tierNote, modelsRefreshed } = await syncModelsAfterAuth(refreshModels);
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
      const picked = await pickAccount(ctx, notify, "Remove Isolated Antigravity Account", removable, {
        actionHint: "remove",
        emptyMessage:
          "No removable isolated accounts. Use /agyrs logout default to sign out of the built-in account.",
      });
      if (!picked) return;
      name = picked.id;
    }
    await runRemoveAccountFlow(deps, { name });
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
        const picked = await pickAccount(
          ctx,
          notify,
          "Enable Antigravity Account",
          accounts.filter((a) => a.disabled),
          { actionHint: "enable", emptyMessage: "All Antigravity accounts are already enabled." }
        );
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
        const picked = await pickAccount(ctx, notify, "Disable Antigravity Account", enabledAccounts, {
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
    if (parts[2]?.startsWith("-")) {
      notify("Usage: /agyrs account usage [name]");
      return;
    }
    const name = parts[2] || undefined;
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
        optionActions.set(`Cooldown: ${secs}s — ${preset.description}${curTag}`, {
          kind: "cooldown",
          cooldownSecs: secs,
        });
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
        const parsed = parseCooldownSecs(entered);
        if (parsed === null) {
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
    } else if (/^\d+$/.test(toggleRaw)) {
      cooldownRaw = toggleRaw;
    } else {
      notify("Usage: /agyrs account failover [on|off] [cooldown_secs]");
      return;
    }

    let cooldownSecs;
    if (cooldownRaw !== undefined) {
      const parsedCooldown = parseCooldownSecs(cooldownRaw);
      if (parsedCooldown === null) {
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
