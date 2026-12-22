import { loadModeSnapshotSync } from "./bridge.js";
import {
  handleAgyrsAccountCommand,
  handleAgyrsLoginCommand,
  handleAgyrsLogoutCommand,
  suggestNextAccountName,
} from "./commands-account.js";
import { getAgyrsArgumentCompletions } from "./commands-completions.js";
import { handleAgyrsImageCommand } from "./images.js";

export {
  getAgyrsArgumentCompletions,
  handleAgyrsAccountCommand,
  handleAgyrsLoginCommand,
  handleAgyrsLogoutCommand,
  suggestNextAccountName,
};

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
        label: "bridged — Bridge OMP tools via loopback MCP + native ACP tools (recommended)",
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
      if (ctx) store.setLatestCtx(ctx);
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
          const lines =
            report?.ok === false
              ? [
                  `agyrs-omp ERROR: ${report.error || "failed to connect to Antigravity ACP"}`,
                  `agy binary: ${report.agyBin || "not-found"}`,
                  `Account: ${report.activeAccount || "default"}${acctEmail} | Pool: ${report.enabledAccountCount ?? 1}/${report.accountCount ?? 1} | Auto-failover: ${report.autoFailover === false ? "off" : "on"}`,
                  `Mode: tool=${report.toolMode}, permission=${report.permissionMode}, skipPermissions=${report.dangerouslySkipPermissions}, isolated=${report.isolateGeminiDir} | Active sessions: ${report.activeSessions}`,
                ]
              : [
                  `agyrs-omp OK (${report.agentInfo?.name || "Antigravity ACP"} v${report.agentInfo?.version || "?"})`,
                  `Account: ${report.activeAccount || "default"}${acctEmail} | Pool: ${report.enabledAccountCount ?? 1}/${report.accountCount ?? 1} | Auto-failover: ${report.autoFailover === false ? "off" : "on"}`,
                  `Tier: ${report.tierName || "unknown"} | Models: ${report.modelCount}`,
                  `Mode: tool=${report.toolMode}, permission=${report.permissionMode}, skipPermissions=${report.dangerouslySkipPermissions}, isolated=${report.isolateGeminiDir} | Active sessions: ${report.activeSessions}`,
                  `Nano Banana: available via ${report.nanoBanana?.via} (dispatcher: ${report.nanoBanana?.dispatcherModel})`,
                ];
          if (report.update?.updateAvailable && report.update?.latestVersion) {
            if (report.update.installedVersion === report.update.latestVersion) {
              lines.push(
                `Update installed: v${report.update.latestVersion} (running v${report.update.currentVersion}) — restart OMP to load it`
              );
            } else {
              lines.push(
                `Update available: v${report.update.latestVersion} (current v${report.update.currentVersion}) — run /agyrs update`
              );
            }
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
              if (res.installedVersion === res.latestVersion) {
                notify(
                  `agyrs-omp v${res.latestVersion} is already installed (running v${res.currentVersion}). Restart OMP to load it.`
                );
              } else {
                notify(
                  `Update available: agyrs-omp v${res.latestVersion} (current v${res.currentVersion}). Run /agyrs update to install.`
                );
              }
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
