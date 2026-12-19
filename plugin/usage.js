import { PROVIDER_ID } from "./bridge.js";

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

export function createUsageProvider(bridge) {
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
