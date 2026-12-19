import {
  CUSTOM_API_ID,
  FALLBACK_MODELS,
  loadCachedModelsSync,
  normalizeCachedModel,
  PROVIDER_ID,
  RustBridgeClient,
} from "./bridge.js";
import { registerAgyrsCommand } from "./commands.js";
import {
  buildPulsingStatusSpans,
  collectInlineImageSpecs,
  formatImageToolResult,
  formatPromptSnippet,
  IMAGE_MESSAGE_TYPE,
  loadHostTui,
  renderNanoBananaImageNode,
} from "./images.js";
import { createSessionLifecycleHandlers, ExtensionSessionStore } from "./lifecycle.js";
import { createStreamSimple } from "./stream.js";
import { createUsageProvider, formatAccountSwitchNotice } from "./usage.js";

export {
  AssistantEventStream,
  CUSTOM_API_ID,
  FALLBACK_MODELS,
  loadCachedModelsSync,
  loadConfiguredAccountsSync,
  normalizeCachedModel,
  PROVIDER_ID,
  readConfigSync,
  resolveSidecarBinary,
  resolveStateDir,
  RustBridgeClient,
} from "./bridge.js";
export {
  buildTurnActivitySpans,
  formatElapsedDuration,
  formatTurnActivityWorkingMessage,
  IMAGE_PULSE_FRAMES,
  mountPulsingWidget,
  startTurnActivityMonitor,
  TURN_ACTIVITY_ELAPSED_AFTER_MS,
  TURN_ACTIVITY_SHOW_DELAY_MS,
  TURN_ACTIVITY_WIDGET_KEY,
} from "./activity.js";
export { handleAgyrsModeCommand, registerAgyrsCommand } from "./commands.js";
export {
  handleAgyrsAccountCommand,
  handleAgyrsLoginCommand,
  handleAgyrsLogoutCommand,
  suggestNextAccountName,
} from "./commands-account.js";
export { getAgyrsArgumentCompletions } from "./commands-completions.js";
export {
  buildPulsingStatusSpans,
  collectInlineImageSpecs,
  formatImageToolResult,
  formatPromptSnippet,
  handleAgyrsImageCommand,
  IMAGE_LOADING_WIDGET_KEY,
  IMAGE_MESSAGE_TYPE,
  inspectImageHeader,
  readImageDimensions,
  renderNanoBananaImageNode,
  sniffImageMimeFromBytes,
  startImageLoadingIndicator,
} from "./images.js";
export {
  createSessionLifecycleHandlers,
  ExtensionSessionStore,
  getContextAgentKey,
  getContextSessionId,
  isSubagentContext,
} from "./lifecycle.js";
export {
  buildSystemPromptSignature,
  buildToolsSignature,
  createStreamSimple,
  emptyUsage,
  LiveStreamPacer,
  mapUsage,
  snapshotPartial,
} from "./stream.js";
export {
  buildOmpUsageReport,
  createUsageProvider,
  formatAccountList,
  formatAccountSwitchNotice,
  formatAccountUsage,
} from "./usage.js";

export default async function agyrsOmpExtension(pi) {
  const hostTui = await loadHostTui();
  const store = new ExtensionSessionStore();

  const bridge = new RustBridgeClient(
    (msg) => {
      if (msg.event === "permission_request") {
        store.permissionQueue = store.permissionQueue
          .then(async () => {
            let allowed = false;
            const latestCtx = store.latestCtx;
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
        store.sessionIpcCache.clear();
        invalidateOmpUsageCache();
        if (msg.automatic) {
          const notice = formatAccountSwitchNotice(msg);
          if (store.latestCtx?.ui?.notify) {
            store.latestCtx.ui.notify(notice);
          } else {
            pi.logger?.info?.(notice);
          }
        }
      } else if (msg.event === "update_status") {
        const notice = typeof msg.message === "string" ? msg.message.trim() : "";
        if (notice && !store.notifiedUpdate) {
          if (typeof store.latestCtx?.ui?.notify === "function") {
            store.notifiedUpdate = true;
            store.pendingUpdateNotice = null;
            store.latestCtx.ui.notify(notice);
          } else {
            store.pendingUpdateNotice = notice;
            pi.logger?.info?.(notice);
          }
        }
      }
    },
    () => {
      store.resetOnBridgeReset();
    }
  );

  const streamSimple = createStreamSimple({ bridge, store, pi, hostTui });

  function registerWithModels(models) {
    store.registeredModels = Array.isArray(models) ? models : store.registeredModels;
    pi.registerProvider(PROVIDER_ID, {
      api: CUSTOM_API_ID,
      baseUrl: "http://127.0.0.1:1",
      apiKey: "antigravity-acp",
      models: store.registeredModels,
      streamSimple,
      usage: createUsageProvider(bridge),
    });
  }

  function invalidateOmpUsageCache(ctx, { skipReregister = false } = {}) {
    if (!skipReregister) {
      try {
        // Re-registering with a fresh `usage` object triggers OMP's
        // `authStorage.usage.setProvider` -> `cache.invalidateForProvider(PROVIDER_ID)`
        // so `/usage` reflects account/failover changes immediately without waiting for TTL.
        if (store.registeredModels.length > 0 && typeof pi.registerProvider === "function") {
          registerWithModels(store.registeredModels);
        }
      } catch {}
    }
    try {
      const targetCtx = ctx || store.latestCtx;
      targetCtx?.modelRegistry?.authStorage?.usage?.invalidate?.(PROVIDER_ID)?.catch?.(() => {});
    } catch {}
  }

  function handleAuthOrPoolChanged(ctx, { modelsRefreshed = false } = {}) {
    store.sessionIpcCache.clear();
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
      const discovered =
        Array.isArray(initInfo?.models) && initInfo.models.length > 0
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
        hostTui,
        store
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
          hostTui,
          store
        );
      },
      async execute(_toolCallId, params, signal, onUpdate, ctx) {
        const cwd = ctx?.cwd || pi.cwd || process.cwd();
        const turnId = store.nextTurnId("img");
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
              hostTui,
              store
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

  registerAgyrsCommand({
    pi,
    bridge,
    store,
    hostTui,
    registerWithModels,
    handleAuthOrPoolChanged,
  });

  const lifecycle = createSessionLifecycleHandlers({
    bridge,
    store,
    defaultCwd: () => pi.cwd || process.cwd(),
    onWarmupResult: (res, ctx) => {
      if (Array.isArray(res?.models) && res.models.length > 0) {
        registerWithModels(res.models);
      }
      if (
        !store.notifiedUpdate &&
        res?.update?.updateAvailable &&
        res?.update?.latestVersion &&
        ctx?.ui?.notify
      ) {
        store.notifiedUpdate = true;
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
