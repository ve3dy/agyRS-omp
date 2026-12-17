import assert from "node:assert/strict";
import test from "node:test";
import {
  AssistantEventStream,
  buildSystemPromptSignature,
  buildToolsSignature,
  emptyUsage,
  formatImageToolResult,
  mapUsage,
  normalizeCachedModel,
  snapshotPartial,
} from "./index.js";

test("mapUsage does not double-count thoughtTokens and includes cache tokens in total fallback", () => {
  // Exact live agy acp turnUsage where outputTokens (23) already includes thoughtTokens (21)
  const u = mapUsage({
    inputTokens: 18806,
    outputTokens: 23,
    cachedReadTokens: 0,
    cachedWriteTokens: 0,
    thoughtTokens: 21,
    totalTokens: 18829,
  });
  assert.equal(u.input, 18806);
  assert.equal(u.output, 23);
  assert.equal(u.reasoningTokens, 21);
  assert.equal(u.cacheRead, 0);
  assert.equal(u.totalTokens, 18829);

  // Fallback total when totalTokens omitted must include cacheRead + cacheWrite
  const u2 = mapUsage({
    inputTokens: 2915,
    outputTokens: 72,
    cachedReadTokens: 16350,
    cachedWriteTokens: 100,
    thoughtTokens: 31,
  });
  assert.equal(u2.output, 72);
  assert.equal(u2.reasoningTokens, 31);
  assert.equal(u2.totalTokens, 2915 + 72 + 16350 + 100);
});

test("snapshotPartial deep-clones text/thinking blocks so earlier events do not mutate", () => {
  const partial = {
    role: "assistant",
    content: [{ type: "text", text: "Hello" }],
    usage: emptyUsage(),
  };
  const snap1 = snapshotPartial(partial);
  partial.content[0].text += " world";
  const snap2 = snapshotPartial(partial);

  assert.equal(snap1.content[0].text, "Hello");
  assert.equal(snap2.content[0].text, "Hello world");
});

test("AssistantEventStream delivers ordered events and resolves result()", async () => {
  const stream = new AssistantEventStream();
  const finalMsg = { role: "assistant", content: [{ type: "text", text: "ok" }], stopReason: "stop" };
  stream.push({ type: "start", partial: { content: [] } });
  stream.push({ type: "text_delta", contentIndex: 0, delta: "ok" });
  stream.push({ type: "done", reason: "stop", message: finalMsg });
  stream.end(finalMsg);

  const seen = [];
  for await (const ev of stream) {
    seen.push(ev.type);
  }
  assert.deepEqual(seen, ["start", "text_delta", "done"]);
  assert.deepEqual(await stream.result(), finalMsg);
});

test("signatures and model normalization stay deterministic", () => {
  const sigA = buildToolsSignature([{ name: "read", description: "Read file" }]);
  const sigB = buildToolsSignature([{ name: "read", description: "Read file" }]);
  const sigC = buildToolsSignature([{ name: "bash", description: "Run cmd" }]);
  assert.equal(sigA, sigB);
  assert.notEqual(sigA, sigC);

  assert.notEqual(buildSystemPromptSignature("abc"), buildSystemPromptSignature("abcd"));

  const m = normalizeCachedModel({
    id: "gemini-4-neon",
    name: "Gemini 4 Neon",
    efforts: ["low", "high"],
    supportsImages: true,
  });
  assert.equal(m.name, "Gemini 4 Neon (Antigravity ACP)");
  assert.equal(m.promptCache, true);
  assert.deepEqual(m.thinking, { mode: "effort", efforts: ["low", "high"] });
  assert.deepEqual(m.input, ["text", "image"]);

  const imgRes = formatImageToolResult({
    savedPaths: ["/tmp/a.png"],
    images: [{ mimeType: "image/png", data: "AAAA" }],
  });
  assert.equal(imgRes.content.length, 2);
  assert.equal(imgRes.content[1].type, "image");
});
