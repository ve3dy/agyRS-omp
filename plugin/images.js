import fs from "node:fs";
import path from "node:path";
import { IMAGE_PULSE_FRAMES, mountPulsingWidget } from "./activity.js";
import { defaultSessionStore } from "./lifecycle.js";

export const IMAGE_MESSAGE_TYPE = "agyrs-nano-banana-image";
export const IMAGE_LOADING_WIDGET_KEY = "agyrs-nano-banana-loading";
const MAX_PREVIEW_IMAGE_BYTES = 20 * 1024 * 1024;

export async function loadHostTui() {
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

export function inspectImageHeader(bytes) {
  const b = toUint8Array(bytes);
  if (!b || b.length < 3) return null;

  // PNG: 8-byte signature + IHDR chunk (width at 16..19, height at 20..23)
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
    if (b.length >= 24) {
      const width = ((b[16] << 24) | (b[17] << 16) | (b[18] << 8) | b[19]) >>> 0;
      const height = ((b[20] << 24) | (b[21] << 16) | (b[22] << 8) | b[23]) >>> 0;
      if (width > 0 && height > 0) return { mimeType: "image/png", width, height };
    }
    return { mimeType: "image/png", width: null, height: null };
  }

  // GIF87a / GIF89a
  if (
    b.length >= 6 &&
    b[0] === 0x47 &&
    b[1] === 0x49 &&
    b[2] === 0x46 &&
    b[3] === 0x38 &&
    (b[4] === 0x37 || b[4] === 0x39) &&
    b[5] === 0x61
  ) {
    if (b.length >= 10) {
      const width = b[6] | (b[7] << 8);
      const height = b[8] | (b[9] << 8);
      if (width > 0 && height > 0) return { mimeType: "image/gif", width, height };
    }
    return { mimeType: "image/gif", width: null, height: null };
  }

  // WebP (RIFF....WEBP)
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
    if (b.length >= 30) {
      const chunk = String.fromCharCode(b[12], b[13], b[14], b[15]);
      let width = 0;
      let height = 0;
      if (chunk === "VP8X") {
        width = 1 + (b[24] | (b[25] << 8) | (b[26] << 16));
        height = 1 + (b[27] | (b[28] << 8) | (b[29] << 16));
      } else if (chunk === "VP8L" && b[20] === 0x2f) {
        const bits = (b[21] | (b[22] << 8) | (b[23] << 16) | (b[24] << 24)) >>> 0;
        width = (bits & 0x3fff) + 1;
        height = ((bits >>> 14) & 0x3fff) + 1;
      } else if (chunk === "VP8 " && b[23] === 0x9d && b[24] === 0x01 && b[25] === 0x2a) {
        width = (b[26] | (b[27] << 8)) & 0x3fff;
        height = (b[28] | (b[29] << 8)) & 0x3fff;
      }
      if (width > 0 && height > 0) return { mimeType: "image/webp", width, height };
    }
    return { mimeType: "image/webp", width: null, height: null };
  }

  // JPEG: walk markers to find SOF frame header
  if (b[0] === 0xff && b[1] === 0xd8 && b[2] === 0xff) {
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
        if (width > 0 && height > 0) return { mimeType: "image/jpeg", width, height };
        break;
      }
      i += segLen;
    }
    return { mimeType: "image/jpeg", width: null, height: null };
  }

  return null;
}

export function sniffImageMimeFromBytes(bytes, filePath = "") {
  const info = inspectImageHeader(bytes);
  if (info?.mimeType) return info.mimeType;
  const ext = path.extname(String(filePath || "")).toLowerCase();
  if (ext === ".jpg" || ext === ".jpeg") return "image/jpeg";
  if (ext === ".webp") return "image/webp";
  if (ext === ".gif") return "image/gif";
  return "image/png";
}

export function readImageDimensions(bytes) {
  const info = inspectImageHeader(bytes);
  return info && info.width > 0 && info.height > 0
    ? { width: info.width, height: info.height }
    : null;
}

export function formatPromptSnippet(prompt, maxLen = 72) {
  const clean = String(prompt || "")
    .replace(/\s+/g, " ")
    .trim();
  if (!clean) return "";
  if (clean.length <= maxLen) return clean;
  return `${clean.slice(0, Math.max(1, maxLen - 1)).trimEnd()}…`;
}

function registerInlineImageBytes(bytes, mimeType, filePath, hostTui) {
  const u8 = toUint8Array(bytes);
  if (!u8 || u8.length === 0 || !hostTui?.blobs?.registerBlob) return null;
  const info = inspectImageHeader(u8);
  if (!info || !(info.width > 0 && info.height > 0)) return null;
  const mime = mimeType || info.mimeType || sniffImageMimeFromBytes(u8, filePath);
  const blobId = hostTui.blobs.registerBlob(u8, mime);
  return {
    blobId,
    width: info.width,
    height: info.height,
    mimeType: mime,
    path: filePath || "",
    alt: filePath ? path.basename(filePath) : "Nano Banana image",
  };
}

function resolveInlineImageFromBase64(img, hostTui, store) {
  if (!img?.data || !hostTui?.blobs?.registerBlob) return null;
  try {
    const buf = Buffer.from(img.data, "base64");
    const u8 = new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
    const spec = registerInlineImageBytes(u8, img.mimeType, img.path, hostTui);
    if (spec && img.path) {
      try {
        const st = fs.statSync(img.path);
        store.setBoundedBlobCache(`file:${img.path}:${st.mtimeMs}:${st.size}`, spec);
      } catch {
        store.setBoundedBlobCache(`path:${img.path}`, spec);
      }
    }
    return spec;
  } catch {
    return null;
  }
}

function resolveInlineImageFromPath(filePath, hostTui, store) {
  if (!filePath || !hostTui?.blobs?.registerBlob) return null;
  try {
    const st = fs.statSync(filePath);
    if (!st.isFile() || st.size === 0 || st.size > MAX_PREVIEW_IMAGE_BYTES) return null;
    const cacheKey = `file:${filePath}:${st.mtimeMs}:${st.size}`;
    const cached = store.getBlobCache(cacheKey);
    if (cached) return cached;
    const buf = fs.readFileSync(filePath);
    const u8 = new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
    const spec = registerInlineImageBytes(u8, undefined, filePath, hostTui);
    if (spec) store.setBoundedBlobCache(cacheKey, spec);
    return spec;
  } catch {
    return store.getBlobCache(`path:${filePath}`) || null;
  }
}

export function collectInlineImageSpecs(
  { savedPaths = [], images = [] },
  hostTui,
  store = defaultSessionStore
) {
  if (!hostTui?.blobs?.registerBlob) return [];
  const specs = [];
  const seenPaths = new Set();

  if (Array.isArray(images)) {
    for (const img of images) {
      const spec = resolveInlineImageFromBase64(img, hostTui, store);
      if (spec) {
        specs.push(spec);
        if (spec.path) seenPaths.add(spec.path);
      }
    }
  }

  if (Array.isArray(savedPaths)) {
    for (const p of savedPaths) {
      if (!p || seenPaths.has(p)) continue;
      const spec = resolveInlineImageFromPath(p, hostTui, store);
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
    { t: frame.glyph, s: "accent" },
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
  {
    store = defaultSessionStore,
    hostTui,
    prompt = "",
    label = "Generating image with Antigravity Nano Banana…",
  } = {}
) {
  const token = store.nextLoadingWidgetToken();
  const startedAt = Date.now();
  const snippet = formatPromptSnippet(prompt, 64);
  const widgetHandle = mountPulsingWidget({
    ctx,
    key: IMAGE_LOADING_WIDGET_KEY,
    hostTui,
    isCurrent: () => store.activeLoadingWidgetToken === token,
    buildSpans: (frameIndex) =>
      buildPulsingStatusSpans({
        frameIndex,
        label,
        prompt,
        startedAt,
      }),
    buildPlainLines: () => [snippet ? `◉ ${label} · ${snippet}` : `◉ ${label}`],
  });

  if (!widgetHandle && typeof ctx?.ui?.notify === "function") {
    ctx.ui.notify(label);
  }

  return function stopImageLoadingIndicator() {
    widgetHandle?.unmount();
  };
}

export function renderNanoBananaImageNode(
  { prompt = "", savedPaths = [], images = [], rawText = "", showHeader = true },
  hostTui,
  store = defaultSessionStore
) {
  if (!hostTui?.tui?.jsx) return undefined;
  const { jsx } = hostTui.tui;
  const specs = collectInlineImageSpecs({ savedPaths, images }, hostTui, store);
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

  const renderImage = (spec) =>
    jsx("image", {
      blob: spec.blobId,
      w: spec.width,
      h: spec.height,
      max: { w: "60ch", h: "24em" },
      alt: spec.alt,
    });

  const paths = Array.isArray(savedPaths) ? savedPaths : [];
  for (const p of paths) {
    const spec = specsByPath.get(p);
    if (spec) {
      children.push(renderImage(spec));
      children.push(jsx("text", { spans: [{ t: p, s: "dim" }] }));
    } else {
      children.push(jsx("text", { spans: [{ t: p, s: "muted" }] }));
    }
  }

  for (const spec of orphanSpecs) {
    children.push(renderImage(spec));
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

export async function handleAgyrsImageCommand(
  rawPrompt,
  { bridge, ctx, pi, notify, cwd, hostTui, store = defaultSessionStore }
) {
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

  const stopLoading = startImageLoadingIndicator(ctx, { store, hostTui, prompt });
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
    collectInlineImageSpecs(
      { savedPaths: paths, images: Array.isArray(res?.images) ? res.images : [] },
      hostTui,
      store
    );
    pi.sendMessage({
      customType: IMAGE_MESSAGE_TYPE,
      content: fallbackText,
      display: true,
      excludeFromContext: true,
      details: {
        prompt,
        savedPaths: paths,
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
