import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import agyrsOmpExtension, {
  AssistantEventStream,
  buildOmpUsageReport,
  buildSystemPromptSignature,
  buildToolsSignature,
  emptyUsage,
  formatAccountList,
  formatAccountSwitchNotice,
  buildPulsingStatusSpans,
  formatAccountUsage,
  formatImageToolResult,
  getAgyrsArgumentCompletions,
  handleAgyrsAccountCommand,
  handleAgyrsImageCommand,
  handleAgyrsLoginCommand,
  handleAgyrsLogoutCommand,
  handleAgyrsModeCommand,
  IMAGE_LOADING_WIDGET_KEY,
  IMAGE_MESSAGE_TYPE,
  IMAGE_PULSE_FRAMES,
  loadCachedModelsSync,
  loadConfiguredAccountsSync,
  mapUsage,
  normalizeCachedModel,
  readImageDimensions,
  renderNanoBananaImageNode,
  resolveSidecarBinary,
  snapshotPartial,
  sniffImageMimeFromBytes,
  startImageLoadingIndicator,
  suggestNextAccountName,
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
  // Same length and identical first/last 64 chars, differing only in the middle
  const pad = "x".repeat(80);
  const midA = `${pad}MIDDLE_A${pad}`;
  const midB = `${pad}MIDDLE_B${pad}`;
  assert.equal(midA.length, midB.length);
  assert.notEqual(buildSystemPromptSignature(midA), buildSystemPromptSignature(midB));
  assert.equal(buildSystemPromptSignature(midA), buildSystemPromptSignature(midA));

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

test("multi-account formatting helpers render status, cooldowns, usage, and failover notices", () => {
  const listText = formatAccountList({
    activeAccount: "work",
    autoFailover: true,
    failoverCooldownSecs: 300,
    accounts: [
      {
        id: "default",
        active: false,
        isolatedHome: false,
        disabled: false,
        email: "primary@gmail.com",
        signedIn: true,
        health: { inCooldown: true, cooldownRemainingSecs: 240, lastReason: "quota_or_rate_limit" },
      },
      {
        id: "work",
        active: true,
        isolatedHome: true,
        disabled: false,
        email: "work@company.com",
        tierName: "Ultra",
        signedIn: true,
        health: { inCooldown: false, cooldownRemainingSecs: 0 },
      },
    ],
  });
  assert.match(listText, /active: work \| auto-failover: on, cooldown: 300s/);
  assert.match(listText, /default\s+primary@gmail\.com.*cooldown 240s/);
  assert.match(listText, /\* work\s+work@company\.com.*Ultra/);

  const usageText = formatAccountUsage(
    {
      activeAccount: "default",
      accounts: [
        {
          id: "default",
          active: true,
          email: "primary@gmail.com",
          usage: [
            {
              modelGroup: "Gemini Models",
              window: "Weekly Limit Remaining",
              remaining: "87%",
              resetsAt: "2026-12-23T10:49:59Z",
            },
          ],
        },
      ],
    },
    Date.parse("2026-12-17T16:49:59Z")
  );
  assert.match(usageText, /\* default \(primary@gmail\.com\)/);
  assert.match(usageText, /Gemini 7d\s+87%\s+resets in 5d18h/);

  const autoNotice = formatAccountSwitchNotice({
    from: "default",
    to: "work",
    reason: "quota/rate limit",
    automatic: true,
    cooldownSecs: 300,
  });
  assert.equal(
    autoNotice,
    "[agyrs-omp] Auto-failover: switched account default -> work (quota/rate limit; default cooling down 300s)"
  );
});

test("getAgyrsArgumentCompletions completes top-level subcommands, mode, update, login, and logout args", () => {
  const sampleAccounts = [
    { id: "default", active: true, disabled: false, email: "main@gmail.com", tierName: "Ultra", isolatedHome: false },
    { id: "work", active: false, disabled: false, email: "work@co.com", tierName: null, isolatedHome: true },
  ];
  const opts = { getAccounts: () => sampleAccounts };

  const topAll = getAgyrsArgumentCompletions("", opts);
  assert.deepEqual(
    topAll.map((i) => i.label),
    ["doctor", "login", "logout", "account", "models", "mode", "image", "update"]
  );
  // No completion item should append a trailing space (prevents double spaces when pressing Space for nested args)
  for (const item of topAll) {
    assert.ok(!item.value.endsWith(" "), `unexpected trailing space in completion value: ${JSON.stringify(item.value)}`);
  }
  assert.equal(topAll.find((i) => i.label === "account").value, "account");
  assert.equal(topAll.find((i) => i.label === "mode").value, "mode");
  assert.equal(topAll.find((i) => i.label === "doctor").value, "doctor");
  assert.equal(topAll.find((i) => i.label === "login").value, "login");
  assert.equal(topAll.find((i) => i.label === "logout").value, "logout");

  const filteredTop = getAgyrsArgumentCompletions("mo", opts);
  assert.deepEqual(
    filteredTop.map((i) => i.label),
    ["models", "mode"]
  );

  // mode <bridged|native-acp> [yolo|auto-edit|default]
  const toolModes = getAgyrsArgumentCompletions("mode ", opts);
  assert.deepEqual(
    toolModes.map((i) => i.value),
    ["mode bridged", "mode native-acp"]
  );
  const permModes = getAgyrsArgumentCompletions("mode bridged ", opts);
  assert.deepEqual(
    permModes.map((i) => i.value),
    ["mode bridged yolo", "mode bridged auto-edit", "mode bridged default"]
  );
  const filteredPerm = getAgyrsArgumentCompletions("mode native-acp au", opts);
  assert.deepEqual(
    filteredPerm.map((i) => i.value),
    ["mode native-acp auto-edit"]
  );
  assert.equal(getAgyrsArgumentCompletions("mode bridged yolo ", opts), null);

  // update [--check|--force]
  const updateFlags = getAgyrsArgumentCompletions("update ", opts);
  assert.deepEqual(
    updateFlags.map((i) => i.value),
    ["update --check", "update --force"]
  );
  const remainingUpdateFlags = getAgyrsArgumentCompletions("update --check ", opts);
  assert.deepEqual(
    remainingUpdateFlags.map((i) => i.value),
    ["update --check --force"]
  );
  assert.equal(getAgyrsArgumentCompletions("update --check --force ", opts), null);

  // login [add|<account>|<method>]
  const loginFirst = getAgyrsArgumentCompletions("login ", opts);
  assert.deepEqual(
    loginFirst.map((i) => i.label),
    ["add", "default", "work", "oauth-personal", "gemini-api-key", "agent-platform"]
  );
  assert.deepEqual(
    getAgyrsArgumentCompletions("login work ", opts).map((i) => i.label),
    ["oauth-personal", "gemini-api-key", "agent-platform"]
  );
  assert.deepEqual(
    getAgyrsArgumentCompletions("login personal ", opts).map((i) => i.label),
    ["--no-login", "oauth-personal", "gemini-api-key", "agent-platform"]
  );
  assert.equal(getAgyrsArgumentCompletions("login oauth-personal ", opts), null);

  // logout [<account>] [--keep]
  const logoutFirst = getAgyrsArgumentCompletions("logout ", opts);
  assert.deepEqual(
    logoutFirst.map((i) => i.value),
    ["logout default", "logout work"]
  );
  assert.match(logoutFirst[0].description, /sign out\)$/);
  assert.match(logoutFirst[1].description, /sign out & remove\)$/);
  assert.deepEqual(
    getAgyrsArgumentCompletions("logout work ", opts).map((i) => i.value),
    ["logout work --keep"]
  );
  assert.equal(getAgyrsArgumentCompletions("logout default ", opts), null);

  // Terminal / free-form subcommands return null
  assert.equal(getAgyrsArgumentCompletions("doctor ", opts), null);
  assert.equal(getAgyrsArgumentCompletions("models ", opts), null);
  assert.equal(getAgyrsArgumentCompletions("image a cat", opts), null);
});

test("getAgyrsArgumentCompletions completes account actions and dynamic account names", () => {
  const sampleAccounts = [
    { id: "default", active: true, disabled: false, email: "main@gmail.com", tierName: "Ultra", isolatedHome: false },
    { id: "work", active: false, disabled: false, email: "work@co.com", tierName: null, isolatedHome: true },
    { id: "backup", active: false, disabled: true, email: "old@gmail.com", tierName: null, isolatedHome: true },
  ];
  const opts = { getAccounts: () => sampleAccounts };

  const actions = getAgyrsArgumentCompletions("account ", opts);
  assert.deepEqual(
    actions.map((i) => i.label),
    ["list", "add", "use", "login", "logout", "remove", "usage", "enable", "disable", "failover"]
  );

  // login and account login exclude disabled accounts
  assert.deepEqual(
    getAgyrsArgumentCompletions("login ", opts).map((i) => i.label),
    ["add", "default", "work", "oauth-personal", "gemini-api-key", "agent-platform"]
  );
  assert.deepEqual(
    getAgyrsArgumentCompletions("account login ", opts).map((i) => i.value),
    ["account login default", "account login work"]
  );

  // logout --keep <Tab> suggests account IDs (not --keep again)
  const logoutAfterKeep = getAgyrsArgumentCompletions("logout --keep ", opts);
  assert.deepEqual(
    logoutAfterKeep.map((i) => i.value),
    ["logout --keep default", "logout --keep work", "logout --keep backup"]
  );
  assert.match(logoutAfterKeep[1].description, /sign out\)$/);
  assert.equal(getAgyrsArgumentCompletions("logout --keep work ", opts), null);

  // list [--usage]
  assert.deepEqual(
    getAgyrsArgumentCompletions("account list ", opts).map((i) => i.value),
    ["account list --usage"]
  );
  assert.equal(getAgyrsArgumentCompletions("account list --usage ", opts), null);

  // use <enabled account>
  const useItems = getAgyrsArgumentCompletions("account use ", opts);
  assert.deepEqual(
    useItems.map((i) => i.value),
    ["account use default", "account use work"]
  );
  assert.match(useItems[0].description, /main@gmail\.com/);
  assert.match(useItems[0].description, /active/);

  // Legacy aliases still complete when typed explicitly
  assert.deepEqual(
    getAgyrsArgumentCompletions("account remove ", opts).map((i) => i.value),
    ["account remove work", "account remove backup"]
  );

  // enable <disabled account> & disable <enabled account>
  assert.deepEqual(
    getAgyrsArgumentCompletions("account enable ", opts).map((i) => i.value),
    ["account enable backup"]
  );
  assert.deepEqual(
    getAgyrsArgumentCompletions("account disable ", opts).map((i) => i.value),
    ["account disable default", "account disable work"]
  );

  // failover [on|off] [cooldown_secs]
  assert.deepEqual(
    getAgyrsArgumentCompletions("account failover ", opts).map((i) => i.value),
    ["account failover on", "account failover off"]
  );
  assert.deepEqual(
    getAgyrsArgumentCompletions("account failover on ", opts).map((i) => i.label),
    ["60", "180", "300", "600"]
  );
});

test("handleAgyrsLoginCommand supports interactive add-account picker and direct account names", async () => {
  const sampleAccounts = [
    { id: "default", active: true, isolatedHome: false, disabled: false, email: "main@gmail.com", tierName: "Ultra" },
  ];
  assert.equal(suggestNextAccountName(sampleAccounts), "account-2");

  // 1. Interactive `/agyrs login` -> picks "+ Add new account" -> omits name so backend derives it from Gmail
  const calls1 = [];
  const notes1 = [];
  let inputCalled = false;
  const fakeBridge1 = {
    async request(cmd, payload) {
      calls1.push({ cmd, payload });
      if (cmd === "account_list") return { accounts: sampleAccounts };
      if (cmd === "account_add") return { account: payload.name || "alice", email: "alice@gmail.com", signedIn: true };
      return {};
    },
  };
  let seenOptions = null;
  await handleAgyrsLoginCommand(["login"], {
    bridge: fakeBridge1,
    ctx: {
      hasUI: true,
      ui: {
        async select(_title, options) {
          seenOptions = options;
          return options[0]; // "+ Add new account" is first when an account is already signed in
        },
        async input() {
          inputCalled = true;
          return "should-not-be-called";
        },
      },
    },
    notify: (m) => notes1.push(m),
  });
  assert.equal(inputCalled, false);
  assert.match(seenOptions[0], /^\+ Add new account/);
  assert.deepEqual(calls1[1], {
    cmd: "account_add",
    payload: { login: true, method: "oauth-personal" },
  });
  assert.match(notes1.at(-1), /Added and authenticated Antigravity account 'alice' as alice@gmail\.com/);

  // 1b. Direct `/agyrs login add` omits name so backend derives it from signed-in Gmail
  const calls1b = [];
  await handleAgyrsLoginCommand(["login", "add"], {
    bridge: {
      async request(cmd, payload) {
        calls1b.push({ cmd, payload });
        if (cmd === "account_list") return { accounts: sampleAccounts };
        if (cmd === "account_add") return { account: payload.name || "alt", email: "alt@gmail.com" };
        return {};
      },
    },
    ctx: null,
    notify: () => {},
  });
  assert.deepEqual(calls1b[1], {
    cmd: "account_add",
    payload: { login: true, method: "oauth-personal" },
  });

  // 2. Direct `/agyrs login personal` creates new isolated account automatically
  const calls2 = [];
  await handleAgyrsLoginCommand(["login", "personal"], {
    bridge: {
      async request(cmd, payload) {
        calls2.push({ cmd, payload });
        if (cmd === "account_list") return { accounts: sampleAccounts };
        if (cmd === "account_add") return { account: "personal", email: "p@gmail.com" };
        return {};
      },
    },
    ctx: null,
    notify: () => {},
  });
  assert.deepEqual(calls2[1], {
    cmd: "account_add",
    payload: { name: "personal", login: true, method: "oauth-personal" },
  });

  // 3. Direct `/agyrs login default` re-authenticates existing account
  const calls3 = [];
  await handleAgyrsLoginCommand(["login", "default", "gemini-api-key"], {
    bridge: {
      async request(cmd, payload) {
        calls3.push({ cmd, payload });
        if (cmd === "account_list") return { accounts: sampleAccounts };
        if (cmd === "login") return { account: "default", method: "gemini-api-key" };
        return {};
      },
    },
    ctx: null,
    notify: () => {},
  });
  assert.deepEqual(calls3[1], {
    cmd: "login",
    payload: { account: "default", method: "gemini-api-key" },
  });
});

test("handleAgyrsLogoutCommand removes isolated accounts and signs out default", async () => {
  const sampleAccounts = [
    { id: "default", active: false, isolatedHome: false, disabled: false, email: "main@gmail.com" },
    { id: "work", active: true, isolatedHome: true, disabled: false, email: "work@co.com" },
  ];

  // 1. Interactive `/agyrs logout` -> selects isolated "work" -> signs out & removes
  const calls1 = [];
  const notes1 = [];
  await handleAgyrsLogoutCommand(["logout"], {
    bridge: {
      async request(cmd, payload) {
        calls1.push({ cmd, payload });
        if (cmd === "account_list") return { accounts: sampleAccounts };
        if (cmd === "logout") return { account: payload.account };
        if (cmd === "account_remove") return { removed: payload.name, activeAccount: "default" };
        return {};
      },
    },
    ctx: {
      hasUI: true,
      ui: {
        async select(_title, options) {
          assert.match(options[0], /default.*sign out\)/);
          assert.match(options[1], /work.*sign out & remove\)/);
          return options[1];
        },
      },
    },
    notify: (m) => notes1.push(m),
  });
  assert.deepEqual(calls1.map((c) => c.cmd), ["account_list", "account_remove"]);
  assert.deepEqual(calls1[1].payload, { name: "work" });
  assert.match(notes1.at(-1), /Signed out and removed Antigravity account 'work'/);

  // 2. `/agyrs logout work --keep` signs out only without removing
  const calls2 = [];
  await handleAgyrsLogoutCommand(["logout", "work", "--keep"], {
    bridge: {
      async request(cmd, payload) {
        calls2.push({ cmd, payload });
        if (cmd === "account_list") return { accounts: sampleAccounts };
        if (cmd === "logout") return { account: "work" };
        return {};
      },
    },
    ctx: null,
    notify: () => {},
  });
  assert.deepEqual(calls2.map((c) => c.cmd), ["account_list", "logout"]);

  // 3. `/agyrs logout default` signs out default without calling account_remove
  const calls3 = [];
  await handleAgyrsLogoutCommand(["logout", "default"], {
    bridge: {
      async request(cmd, payload) {
        calls3.push({ cmd, payload });
        if (cmd === "account_list") return { accounts: sampleAccounts };
        if (cmd === "logout") return { account: "default" };
        return {};
      },
    },
    ctx: null,
    notify: () => {},
  });
  assert.deepEqual(calls3.map((c) => c.cmd), ["account_list", "logout"]);

  // 4. `/agyrs logout work` surfaces logoutWarning returned by account_remove without redundant logout call
  const calls4 = [];
  const notes4 = [];
  await handleAgyrsLogoutCommand(["logout", "work"], {
    bridge: {
      async request(cmd, payload) {
        calls4.push({ cmd, payload });
        if (cmd === "account_list") return { accounts: sampleAccounts };
        if (cmd === "account_remove") {
          return { removed: payload.name, activeAccount: "default", logoutWarning: "network offline" };
        }
        return {};
      },
    },
    ctx: null,
    notify: (m) => notes4.push(m),
  });
  assert.deepEqual(calls4.map((c) => c.cmd), ["account_list", "account_remove"]);
  assert.match(notes4.at(-1), /remote sign-out failed \(network offline\)/);
});

test("loadConfiguredAccountsSync reads config.json and registers getArgumentCompletions on /agyrs", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-omp-test-"));
  try {
    fs.writeFileSync(
      path.join(tmpDir, "config.json"),
      JSON.stringify({
        active_account: "work",
        accounts: [
          { id: "default", isolated_home: false, email: "a@example.com", disabled: false },
          { id: "work", isolated_home: true, email: "w@example.com", tier_name: "Pro", disabled: false },
        ],
      })
    );
    fs.writeFileSync(
      path.join(tmpDir, "models-cache.json"),
      JSON.stringify({ schemaVersion: 1, models: [{ id: "gemini-4-neon", name: "Gemini 4 Neon" }] })
    );

    const accounts = loadConfiguredAccountsSync(tmpDir);
    assert.equal(accounts.length, 2);
    assert.equal(accounts[1].id, "work");
    assert.equal(accounts[1].active, true);
    assert.equal(accounts[1].tierName, "Pro");

    const prevStateDir = process.env.AGYRS_OMP_STATE_DIR;
    process.env.AGYRS_OMP_STATE_DIR = tmpDir;
    try {
      let registeredCmd = null;
      let registeredProvider = null;
      const fakePi = {
        registerProvider(id, def) {
          registeredProvider = { id, def };
        },
        registerCommand(name, def) {
          if (name === "agyrs") registeredCmd = def;
        },
        on() {},
      };
      await agyrsOmpExtension(fakePi);
      assert.ok(registeredCmd, "expected /agyrs command to be registered");
      assert.equal(typeof registeredCmd.getArgumentCompletions, "function");
      assert.ok(registeredProvider?.def?.usage, "expected native OMP usage provider to be registered");
      assert.equal(typeof registeredProvider.def.usage.fetchUsage, "function");
      assert.equal(
        registeredProvider.def.usage.minRefreshIntervalMs,
        undefined,
        "minRefreshIntervalMs must be omitted so OMP usage.invalidate() / refresh clears cached reports"
      );
      assert.equal(registeredProvider.def.usage.supports({ provider: "antigravity-acp" }), true);
      assert.equal(registeredProvider.def.usage.supports({ provider: "other" }), false);
      const items = registeredCmd.getArgumentCompletions("account use ");
      assert.deepEqual(
        items.map((i) => i.label),
        ["default", "work"]
      );
    } finally {
      if (prevStateDir === undefined) delete process.env.AGYRS_OMP_STATE_DIR;
      else process.env.AGYRS_OMP_STATE_DIR = prevStateDir;
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("buildOmpUsageReport pools multi-account agy usage rows into 4 compact OMP bars with per-account details", () => {
  const now = Date.parse("2026-12-17T15:42:00Z");
  const report = buildOmpUsageReport(
    {
      activeAccount: "alice",
      accounts: [
        {
          id: "default",
          active: false,
          disabled: false,
          email: "bob.dev@gmail.com",
          usage: [
            {
              modelGroup: "Gemini Models",
              window: "Weekly Limit Remaining",
              remaining: "82%",
              resetsAt: "2026-12-23T10:49:59Z",
            },
            {
              modelGroup: "Gemini Models",
              window: "Five Hour Limit Remaining",
              remaining: "72%",
              resetsAt: "2026-12-17T16:35:12Z",
            },
            {
              modelGroup: "Claude and GPT models",
              window: "Weekly Limit Remaining",
              remaining: "100%",
            },
          ],
        },
        {
          id: "alice",
          active: true,
          disabled: false,
          email: "alice@gmail.com",
          usage: [
            {
              modelGroup: "Gemini Models",
              window: "Five Hour Limit Remaining",
              remaining: "100%",
              resetsAt: "2026-12-17T20:42:15Z",
            },
            {
              modelGroup: "Gemini Models",
              window: "Weekly Limit Remaining",
              remaining: "100%",
              resetsAt: "2026-12-24T06:42:53Z",
            },
            {
              modelGroup: "Claude and GPT models",
              window: "Weekly Limit Remaining",
              remaining: "5%",
              resetsAt: "2026-12-22T14:45:28Z",
            },
          ],
        },
        {
          id: "paused",
          active: false,
          disabled: true,
          email: "paused@gmail.com",
          usage: [
            {
              modelGroup: "Gemini Models",
              window: "Five Hour Limit Remaining",
              remaining: "0%",
            },
          ],
        },
      ],
    },
    now
  );

  assert.equal(report.provider, "antigravity-acp");
  assert.equal(report.fetchedAt, now);
  assert.deepEqual(report.metadata, {
    email: "alice@gmail.com",
    accountId: "alice",
    orgName: "2 accounts pooled",
  });
  assert.deepEqual(report.notes, ["2 accounts pooled (active: alice, 1 disabled)"]);

  // Pooled into concise labels: Gemini before Claude/GPT, 5h before 7d (disabled account excluded)
  assert.deepEqual(
    report.limits.map((l) => l.label),
    ["Gemini 5h", "Gemini 7d", "Claude/GPT 7d"]
  );
  // Gemini 5h: avg(100, 72) = 86% left, heaviest reset from `default` (16:35:12Z)
  assert.equal(report.limits[0].amount.remaining, 86);
  assert.equal(report.limits[0].amount.used, 14);
  assert.equal(report.limits[0].status, "ok");
  assert.equal(report.limits[0].window.resetsAt, Date.parse("2026-12-17T16:35:12Z"));
  assert.deepEqual(report.limits[0].notes, ["alice*: 100% (5h)", "default: 72% (53m)"]);

  // Gemini 7d: avg(100, 82) = 91% left
  assert.equal(report.limits[1].amount.remaining, 91);
  assert.equal(report.limits[1].amount.used, 9);
  assert.equal(report.limits[1].status, "ok");
  assert.deepEqual(report.limits[1].notes, ["alice*: 100% (6d15h)", "default: 82% (5d19h)"]);

  // Claude/GPT 7d: avg(5, 100) = 52.5% left, mixed ok + warning => warning
  assert.equal(report.limits[2].amount.remaining, 52.5);
  assert.equal(report.limits[2].amount.used, 47.5);
  assert.equal(report.limits[2].status, "warning");
  assert.deepEqual(report.limits[2].notes, ["alice*: 5% (4d23h)", "default: 100%"]);

  // Exhausted across all enabled accounts -> status exhausted & soonest reset wins
  const exhausted = buildOmpUsageReport(
    {
      activeAccount: "default",
      accounts: [
        {
          id: "default",
          active: true,
          usage: [{ modelGroup: "Gemini Models", window: "Five Hour Limit Remaining", remaining: "0%", resetsAt: "2026-12-17T18:00:00Z" }],
        },
        {
          id: "alice",
          active: false,
          usage: [{ modelGroup: "Gemini Models", window: "Five Hour Limit Remaining", remaining: "0%", resetsAt: "2026-12-17T16:30:00Z" }],
        },
      ],
    },
    now
  );
  assert.equal(exhausted.limits[0].status, "exhausted");
  assert.equal(exhausted.limits[0].window.resetsAt, Date.parse("2026-12-17T16:30:00Z"));

  // Auto-failover off -> only active account's quota is shown (standby accounts excluded)
  const failoverOff = buildOmpUsageReport(
    {
      activeAccount: "default",
      autoFailover: false,
      accounts: [
        {
          id: "default",
          active: true,
          disabled: false,
          email: "bob.dev@gmail.com",
          usage: [
            { modelGroup: "Gemini Models", window: "Five Hour Limit Remaining", remaining: "60%", resetsAt: "2026-12-17T17:00:00Z" },
            { modelGroup: "Gemini Models", window: "Weekly Limit Remaining", remaining: "75%", resetsAt: "2026-12-23T10:00:00Z" },
          ],
        },
        {
          id: "alice",
          active: false,
          disabled: false,
          email: "alice@gmail.com",
          usage: [
            { modelGroup: "Gemini Models", window: "Five Hour Limit Remaining", remaining: "100%", resetsAt: "2026-12-17T20:00:00Z" },
            { modelGroup: "Gemini Models", window: "Weekly Limit Remaining", remaining: "100%", resetsAt: "2026-12-24T10:00:00Z" },
          ],
        },
      ],
    },
    now
  );
  assert.deepEqual(failoverOff.metadata, {
    email: "bob.dev@gmail.com",
    accountId: "default",
  });
  assert.deepEqual(failoverOff.notes, ["auto-failover off (active: default; 1 standby)"]);
  assert.equal(failoverOff.limits.length, 2);
  assert.equal(failoverOff.limits[0].amount.remaining, 60);
  assert.equal(failoverOff.limits[1].amount.remaining, 75);
  assert.equal(failoverOff.limits[0].notes, undefined);
});

test("handleAgyrsAccountCommand and handleAgyrsModeCommand open interactive pickers when args are omitted", async () => {
  const twoAccounts = [
    { id: "default", active: false, isolatedHome: false, disabled: false, email: "main@gmail.com", tierName: "Ultra" },
    { id: "alice", active: true, isolatedHome: true, disabled: false, email: "alice@gmail.com", tierName: "Ultra" },
  ];

  // 1. `/agyrs account disable` (no name) -> shows enabled accounts picker -> disables chosen account
  const disableCalls = [];
  const disableNotes = [];
  await handleAgyrsAccountCommand(["account", "disable"], {
    bridge: {
      async request(cmd, payload) {
        disableCalls.push({ cmd, payload });
        if (cmd === "account_list") return { accounts: twoAccounts, activeAccount: "alice", autoFailover: true, failoverCooldownSecs: 300 };
        if (cmd === "account_set_enabled") return { account: payload.name, disabled: !payload.enabled, activeAccount: "default" };
        return {};
      },
    },
    ctx: {
      hasUI: true,
      ui: {
        async select(title, options) {
          assert.equal(title, "Disable Antigravity Account");
          assert.equal(options.length, 2);
          return options[1]; // alice
        },
      },
    },
    notify: (m) => disableNotes.push(m),
  });
  assert.deepEqual(disableCalls[1], {
    cmd: "account_set_enabled",
    payload: { name: "alice", enabled: false },
  });
  assert.match(disableNotes[0], /Account 'alice' disabled/);

  // 2. `/agyrs account disable` when only 1 enabled account -> clear recovery message without picker
  const singleNotes = [];
  await handleAgyrsAccountCommand(["account", "disable"], {
    bridge: {
      async request(cmd) {
        if (cmd === "account_list") return { accounts: [twoAccounts[0]], activeAccount: "default" };
        return {};
      },
    },
    ctx: { hasUI: true, ui: { async select() { throw new Error("should not open picker"); } } },
    notify: (m) => singleNotes.push(m),
  });
  assert.match(singleNotes[0], /at least one Antigravity account must remain enabled/);

  // 3. `/agyrs account enable` (no name) -> picks disabled account
  const enableCalls = [];
  await handleAgyrsAccountCommand(["account", "enable"], {
    bridge: {
      async request(cmd, payload) {
        enableCalls.push({ cmd, payload });
        if (cmd === "account_list") {
          return {
            accounts: [
              twoAccounts[0],
              { ...twoAccounts[1], disabled: true, active: false },
            ],
            activeAccount: "default",
          };
        }
        if (cmd === "account_set_enabled") return { account: payload.name, disabled: false, activeAccount: "default" };
        return {};
      },
    },
    ctx: {
      hasUI: true,
      ui: {
        async select(title, options) {
          assert.equal(title, "Enable Antigravity Account");
          assert.equal(options.length, 1);
          assert.match(options[0], /^alice/);
          return options[0];
        },
      },
    },
    notify: () => {},
  });
  assert.deepEqual(enableCalls[1], {
    cmd: "account_set_enabled",
    payload: { name: "alice", enabled: true },
  });

  // 4. `/agyrs account failover` (no args) -> shows toggle + cooldown presets -> toggles off
  const failoverCalls = [];
  const failoverNotes = [];
  let failoverAuthChanged = 0;
  await handleAgyrsAccountCommand(["account", "failover"], {
    bridge: {
      async request(cmd, payload) {
        failoverCalls.push({ cmd, payload });
        if (Object.keys(payload).length === 0) return { autoFailover: true, failoverCooldownSecs: 300 };
        return { autoFailover: payload.enabled ?? true, failoverCooldownSecs: payload.cooldownSecs ?? 300 };
      },
    },
    ctx: {
      hasUI: true,
      ui: {
        async select(title, options) {
          assert.match(title, /currently on, 300s cooldown/);
          assert.equal(options[0], "Turn auto-failover OFF");
          return options[0];
        },
        async input() { return undefined; },
      },
    },
    notify: (m) => failoverNotes.push(m),
    onAuthChanged: () => {
      failoverAuthChanged += 1;
    },
  });
  assert.deepEqual(failoverCalls[1], { cmd: "account_failover", payload: { enabled: false } });
  assert.equal(failoverAuthChanged, 1);
  assert.match(failoverNotes[0], /Auto-failover: off/);

  // 5. `/agyrs account use` (no name) -> picks account and switches
  const useCalls = [];
  await handleAgyrsAccountCommand(["account", "use"], {
    bridge: {
      async request(cmd, payload) {
        useCalls.push({ cmd, payload });
        if (cmd === "account_list") return { accounts: twoAccounts, activeAccount: "alice" };
        if (cmd === "account_use") return { activeAccount: payload.name, email: "main@gmail.com" };
        return {};
      },
    },
    ctx: {
      hasUI: true,
      ui: {
        async select(title, options) {
          assert.equal(title, "Switch Active Antigravity Account");
          return options[0];
        },
      },
    },
    notify: () => {},
  });
  assert.deepEqual(useCalls[1], { cmd: "account_use", payload: { name: "default" } });

  // 6. `/agyrs mode` (no args) -> opens mode picker and updates config
  const modeCalls = [];
  await handleAgyrsModeCommand(["mode"], {
    bridge: {
      async request(cmd, payload) {
        modeCalls.push({ cmd, payload });
        return { tool_mode: payload.toolMode, permission_mode: payload.permissionMode };
      },
    },
    ctx: {
      hasUI: true,
      ui: {
        async select(title, options) {
          assert.match(title, /Antigravity Tool Mode/);
          assert.equal(options.length, 4);
          return options[2]; // native-acp (auto-edit)
        },
      },
    },
    notify: () => {},
  });
  assert.deepEqual(modeCalls[0], {
    cmd: "set_config",
    payload: { toolMode: "native-acp", permissionMode: "auto-edit" },
  });
});

test("loadCachedModelsSync validates schemaVersion === 1", () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-omp-cache-test-"));
  try {
    // Missing schemaVersion -> rejected
    fs.writeFileSync(
      path.join(tmpDir, "models-cache.json"),
      JSON.stringify({ models: [{ id: "gemini-4-neon", name: "Gemini 4 Neon" }] })
    );
    assert.equal(loadCachedModelsSync(tmpDir), null);

    // Wrong schemaVersion -> rejected
    fs.writeFileSync(
      path.join(tmpDir, "models-cache.json"),
      JSON.stringify({ schemaVersion: 2, models: [{ id: "gemini-4-neon", name: "Gemini 4 Neon" }] })
    );
    assert.equal(loadCachedModelsSync(tmpDir), null);

    // schemaVersion === 1 -> accepted
    fs.writeFileSync(
      path.join(tmpDir, "models-cache.json"),
      JSON.stringify({ schemaVersion: 1, models: [{ id: "gemini-4-neon", name: "Gemini 4 Neon" }] })
    );
    const loaded = loadCachedModelsSync(tmpDir);
    assert.equal(loaded?.length, 1);
    assert.equal(loaded[0].id, "gemini-4-neon");
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("resolveSidecarBinary fails clearly on invalid AGYRS_OMP_BIN and accepts executable path", () => {
  const prevBin = process.env.AGYRS_OMP_BIN;
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-omp-bin-test-"));
  try {
    process.env.AGYRS_OMP_BIN = path.join(tmpDir, "does-not-exist");
    assert.throws(() => resolveSidecarBinary(), /AGYRS_OMP_BIN is set to/);

    const fakeBin = path.join(tmpDir, "agyrs-omp");
    fs.writeFileSync(fakeBin, "#!/bin/sh\nexit 0\n");
    fs.chmodSync(fakeBin, 0o755);
    process.env.AGYRS_OMP_BIN = fakeBin;
    assert.equal(resolveSidecarBinary(), fakeBin);
  } finally {
    if (prevBin === undefined) delete process.env.AGYRS_OMP_BIN;
    else process.env.AGYRS_OMP_BIN = prevBin;
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("handleAgyrsLoginCommand separates flags from positional args and excludes disabled accounts", async () => {
  const accounts = [
    { id: "default", active: true, isolatedHome: false, disabled: false, email: "main@gmail.com" },
    { id: "paused", active: false, isolatedHome: true, disabled: true, email: "paused@gmail.com" },
  ];

  // 1. `/agyrs login --no-login` creates next suggested account without launching OAuth
  const calls1 = [];
  await handleAgyrsLoginCommand(["login", "--no-login"], {
    bridge: {
      async request(cmd, payload) {
        calls1.push({ cmd, payload });
        if (cmd === "account_list") return { accounts };
        if (cmd === "account_add") return { account: payload.name };
        return {};
      },
    },
    ctx: null,
    notify: () => {},
  });
  assert.deepEqual(calls1[1], {
    cmd: "account_add",
    payload: { name: "account-2", login: false, method: "oauth-personal" },
  });

  // 2. `/agyrs login add --no-login alice` parses flag before name
  const calls2 = [];
  await handleAgyrsLoginCommand(["login", "add", "--no-login", "alice"], {
    bridge: {
      async request(cmd, payload) {
        calls2.push({ cmd, payload });
        if (cmd === "account_list") return { accounts };
        if (cmd === "account_add") return { account: payload.name };
        return {};
      },
    },
    ctx: null,
    notify: () => {},
  });
  assert.deepEqual(calls2[1], {
    cmd: "account_add",
    payload: { name: "alice", login: false, method: "oauth-personal" },
  });

  // 3. Interactive login picker excludes disabled accounts
  let pickerOptions = [];
  await handleAgyrsLoginCommand(["login"], {
    bridge: {
      async request(cmd) {
        if (cmd === "account_list") return { accounts };
        return {};
      },
    },
    ctx: {
      hasUI: true,
      ui: {
        async select(_title, options) {
          pickerOptions = options;
          return undefined;
        },
      },
    },
    notify: () => {},
  });
  assert.ok(pickerOptions.some((o) => o.includes("default")));
  assert.ok(!pickerOptions.some((o) => o.includes("paused")));
});

test("handleAgyrsAccountCommand handles add --no-login, remove logoutWarning, failover parsing, and picker actions", async () => {
  // 1. `/agyrs account add --no-login alice` parses --no-login before name
  const addCalls = [];
  await handleAgyrsAccountCommand(["account", "add", "--no-login", "alice"], {
    bridge: {
      async request(cmd, payload) {
        addCalls.push({ cmd, payload });
        return { account: payload.name };
      },
    },
    ctx: null,
    notify: () => {},
  });
  assert.deepEqual(addCalls[0], {
    cmd: "account_add",
    payload: { name: "alice", login: false, method: "oauth-personal" },
  });

  // 2. `/agyrs account add alice` calls refreshModels and notifies tier
  let refreshed = 0;
  let authChangedOpts = null;
  const addNotes = [];
  await handleAgyrsAccountCommand(["account", "add", "alice"], {
    bridge: {
      async request(cmd, payload) {
        if (cmd === "account_add") return { account: payload.name, email: "alice@gmail.com" };
        return {};
      },
    },
    ctx: null,
    notify: (m) => addNotes.push(m),
    onAuthChanged: (opts) => {
      authChangedOpts = opts;
    },
    refreshModels: async () => {
      refreshed += 1;
      return { models: [{ id: "gemini-4-neon" }], tierName: "Ultra" };
    },
  });
  assert.equal(refreshed, 1);
  assert.deepEqual(authChangedOpts, { modelsRefreshed: true });
  assert.match(addNotes.at(-1), /tier: Ultra/);

  // 3. `/agyrs account remove work` surfaces logoutWarning
  const rmNotes = [];
  await handleAgyrsAccountCommand(["account", "remove", "work"], {
    bridge: {
      async request() {
        return { removed: "work", activeAccount: "default", logoutWarning: "timeout" };
      },
    },
    ctx: null,
    notify: (m) => rmNotes.push(m),
  });
  assert.match(rmNotes[0], /remote sign-out failed \(timeout\)/);

  // 4. `/agyrs account failover 120` accepts cooldown-only syntax
  const foCalls = [];
  await handleAgyrsAccountCommand(["account", "failover", "120"], {
    bridge: {
      async request(cmd, payload) {
        foCalls.push({ cmd, payload });
        return { autoFailover: true, failoverCooldownSecs: 120 };
      },
    },
    ctx: null,
    notify: () => {},
  });
  assert.deepEqual(foCalls[0], { cmd: "account_failover", payload: { cooldownSecs: 120 } });

  // 5. `/agyrs account failover` rejects out-of-range or non-numeric cooldowns
  for (const badArgs of [
    ["account", "failover", "on", "10"],
    ["account", "failover", "on", "5000"],
    ["account", "failover", "on", "abc"],
    ["account", "failover", "10"],
    ["account", "failover", "9999"],
  ]) {
    let called = false;
    const notes = [];
    await handleAgyrsAccountCommand(badArgs, {
      bridge: {
        async request() {
          called = true;
          return {};
        },
      },
      ctx: null,
      notify: (m) => notes.push(m),
    });
    assert.equal(called, false, `expected no bridge call for ${badArgs.join(" ")}`);
    assert.match(notes[0], /between 15 and 3600/);
  }

  // 6. Bare `/agyrs account` picker includes add and remove
  let accountPickerOpts = [];
  await handleAgyrsAccountCommand(["account"], {
    bridge: {
      async request(cmd) {
        if (cmd === "account_list") {
          return {
            accounts: [{ id: "default", active: true, isolatedHome: false, disabled: false }],
            activeAccount: "default",
            autoFailover: true,
            failoverCooldownSecs: 300,
          };
        }
        return {};
      },
    },
    ctx: {
      hasUI: true,
      ui: {
        async select(_title, options) {
          accountPickerOpts = options;
          return undefined;
        },
      },
    },
    notify: () => {},
  });
  assert.ok(accountPickerOpts.some((o) => /Add a new isolated account/.test(o)));
  assert.ok(accountPickerOpts.some((o) => /Remove an isolated account/.test(o)));
});

test("streamSimple aborts immediately without spawning sidecar when options.deadline is already expired", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-omp-deadline-test-"));
  const prevStateDir = process.env.AGYRS_OMP_STATE_DIR;
  const prevBin = process.env.AGYRS_OMP_BIN;
  try {
    fs.writeFileSync(
      path.join(tmpDir, "models-cache.json"),
      JSON.stringify({ schemaVersion: 1, models: [{ id: "gemini-4-neon", name: "Gemini 4 Neon" }] })
    );
    process.env.AGYRS_OMP_STATE_DIR = tmpDir;
    // Point AGYRS_OMP_BIN at a non-existent path: if streamSimple tried to spawn or send start_turn, it would fail differently.
    process.env.AGYRS_OMP_BIN = path.join(tmpDir, "nonexistent-bin");

    let providerDef = null;
    await agyrsOmpExtension({
      registerProvider(_id, def) {
        providerDef = def;
      },
      registerCommand() {},
      on() {},
    });

    const stream = providerDef.streamSimple(
      { id: "gemini-4-neon", api: "antigravity-acp-v1", provider: "antigravity-acp" },
      { messages: [] },
      { deadline: Date.now() - 1000 }
    );
    const events = [];
    for await (const ev of stream) {
      events.push(ev);
    }
    assert.equal(events.length, 1);
    assert.equal(events[0].type, "error");
    assert.equal(events[0].reason, "aborted");
    const result = await stream.result();
    assert.equal(result.stopReason, "aborted");
    assert.match(result.errorMessage, /Deadline exceeded/);
  } finally {
    if (prevStateDir === undefined) delete process.env.AGYRS_OMP_STATE_DIR;
    else process.env.AGYRS_OMP_STATE_DIR = prevStateDir;
    if (prevBin === undefined) delete process.env.AGYRS_OMP_BIN;
    else process.env.AGYRS_OMP_BIN = prevBin;
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("readImageDimensions & sniffImageMimeFromBytes parse PNG, JPEG, GIF, and WebP headers", () => {
  // Real PNG in repo
  const iconBytes = fs.readFileSync(path.resolve("assets/icon.png"));
  assert.equal(sniffImageMimeFromBytes(iconBytes), "image/png");
  const iconDims = readImageDimensions(iconBytes);
  assert.ok(iconDims && iconDims.width > 0 && iconDims.height > 0);

  // Minimal synthetic JPEG with APP0 + SOF0 (640x480)
  const jpeg = Uint8Array.from([
    0xff, 0xd8,
    0xff, 0xe0, 0x00, 0x04, 0x00, 0x00,
    0xff, 0xc0, 0x00, 0x0b, 0x08,
    0x01, 0xe0, // height = 480
    0x02, 0x80, // width = 640
    0x01, 0x01, 0x11, 0x00,
    0xff, 0xd9,
  ]);
  assert.equal(sniffImageMimeFromBytes(jpeg), "image/jpeg");
  assert.deepEqual(readImageDimensions(jpeg), { width: 640, height: 480 });

  // Minimal GIF89a (320x200)
  const gif = Uint8Array.from([
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61,
    0x40, 0x01, // width = 320 LE
    0xc8, 0x00, // height = 200 LE
  ]);
  assert.equal(sniffImageMimeFromBytes(gif), "image/gif");
  assert.deepEqual(readImageDimensions(gif), { width: 320, height: 200 });

  // Minimal WebP VP8X (1024x768 -> stored as width-1, height-1)
  const webp = new Uint8Array(30);
  webp.set(Buffer.from("RIFF"), 0);
  webp.set(Buffer.from("WEBP"), 8);
  webp.set(Buffer.from("VP8X"), 12);
  const wMinus1 = 1024 - 1;
  const hMinus1 = 768 - 1;
  webp[24] = wMinus1 & 0xff;
  webp[25] = (wMinus1 >> 8) & 0xff;
  webp[26] = (wMinus1 >> 16) & 0xff;
  webp[27] = hMinus1 & 0xff;
  webp[28] = (hMinus1 >> 8) & 0xff;
  webp[29] = (hMinus1 >> 16) & 0xff;
  assert.equal(sniffImageMimeFromBytes(webp), "image/webp");
  assert.deepEqual(readImageDimensions(webp), { width: 1024, height: 768 });

  assert.equal(readImageDimensions(new Uint8Array([1, 2, 3])), null);
});

test("handleAgyrsImageCommand mounts pulsing loading widget and sends inline image message", async () => {
  const iconPath = path.resolve("assets/icon.png");
  const iconB64 = fs.readFileSync(iconPath).toString("base64");

  const registeredBlobs = [];
  const mockHostTui = {
    tui: {
      jsx: (kind, props) => ({ kind, props }),
      signal: (init) => {
        let v = init;
        const fn = () => v;
        fn.set = (next) => { v = next; };
        return fn;
      },
      onCleanup: () => {},
    },
    blobs: {
      registerBlob: (bytes, mime) => {
        const id = `blob_${registeredBlobs.length + 1}`;
        registeredBlobs.push({ id, size: bytes.length, mime });
        return id;
      },
    },
  };

  const widgetCalls = [];
  const sentMessages = [];
  const notifications = [];
  let capturedWidgetDuringRequest = null;

  const bridge = {
    async request(method, payload) {
      assert.equal(method, "generate_image");
      assert.equal(payload.params.prompt, "a watercolor cat");
      // Verify loading widget is active while request is in flight
      assert.equal(widgetCalls.length, 1);
      assert.equal(widgetCalls[0].key, IMAGE_LOADING_WIDGET_KEY);
      assert.equal(widgetCalls[0].opts?.placement, "aboveEditor");
      capturedWidgetDuringRequest = widgetCalls[0].value();
      return {
        savedPaths: [iconPath],
        rawText: iconPath,
        images: [{ path: iconPath, mimeType: "image/png", data: iconB64 }],
      };
    },
  };

  await handleAgyrsImageCommand("a watercolor cat", {
    bridge,
    ctx: {
      hasUI: true,
      mode: "tui",
      ui: {
        setWidget: (key, value, opts) => widgetCalls.push({ key, value, opts }),
        notify: (m) => notifications.push(m),
      },
    },
    pi: {
      sendMessage: (msg) => sentMessages.push(msg),
    },
    notify: (m) => notifications.push(m),
    cwd: process.cwd(),
    hostTui: mockHostTui,
  });

  // Loading widget was mounted with pulsing spans and then cleared on completion
  assert.equal(capturedWidgetDuringRequest.kind, "text");
  const initialSpans = capturedWidgetDuringRequest.props.spans();
  assert.equal(initialSpans[0].t, IMAGE_PULSE_FRAMES[0].glyph);
  assert.match(initialSpans[1].t, /Generating image/);
  assert.equal(widgetCalls.length, 2);
  assert.equal(widgetCalls[1].key, IMAGE_LOADING_WIDGET_KEY);
  assert.equal(widgetCalls[1].value, undefined);

  // Result was delivered via custom message (excluded from LLM context) with inline image renderable
  assert.equal(notifications.length, 0);
  assert.equal(sentMessages.length, 1);
  assert.equal(sentMessages[0].customType, IMAGE_MESSAGE_TYPE);
  assert.equal(sentMessages[0].display, true);
  assert.equal(sentMessages[0].excludeFromContext, true);
  assert.deepEqual(sentMessages[0].details.savedPaths, [iconPath]);
  assert.ok(registeredBlobs.length >= 1);

  const rendered = renderNanoBananaImageNode(
    {
      prompt: sentMessages[0].details.prompt,
      savedPaths: sentMessages[0].details.savedPaths,
      showHeader: true,
    },
    mockHostTui
  );
  assert.equal(rendered.kind, "col");
  const imageChild = rendered.props.children.find((c) => c.kind === "image");
  assert.ok(imageChild, "expected an inline <image> node");
  assert.ok(imageChild.props.blob);
  assert.ok(imageChild.props.w > 0 && imageChild.props.h > 0);
  assert.deepEqual(imageChild.props.max, { w: "60ch", h: "24em" });
});

test("handleAgyrsImageCommand clears loading widget on error and falls back to notify without hostTui", async () => {
  const widgetCalls = [];
  const notifications = [];
  await assert.rejects(
    () =>
      handleAgyrsImageCommand("broken prompt", {
        bridge: {
          async request() {
            throw new Error("boom");
          },
        },
        ctx: {
          hasUI: true,
          mode: "tui",
          ui: {
            setWidget: (key, value, opts) => widgetCalls.push({ key, value, opts }),
            notify: (m) => notifications.push(m),
          },
        },
        pi: { sendMessage() {} },
        notify: (m) => notifications.push(m),
        cwd: process.cwd(),
        hostTui: null,
      }),
    /boom/
  );
  assert.equal(widgetCalls.length, 2);
  assert.equal(widgetCalls[1].value, undefined);

  // Pulsing status spans cycle cleanly across frames and format elapsed time
  const s0 = buildPulsingStatusSpans({ frameIndex: 0, prompt: "sunset", startedAt: 1000, now: 4200 });
  const s3 = buildPulsingStatusSpans({ frameIndex: 3, prompt: "sunset", startedAt: 1000, now: 4200 });
  assert.equal(s0[0].t, IMAGE_PULSE_FRAMES[0].glyph);
  assert.equal(s3[0].t, IMAGE_PULSE_FRAMES[3].glyph);
  assert.ok(s3.some((sp) => sp.t === " (3s)"));
});

test("startImageLoadingIndicator falls back to notify when setWidget is unavailable", () => {
  const notified = [];
  const stop = startImageLoadingIndicator(
    { hasUI: true, ui: { notify: (m) => notified.push(m) } },
    { hostTui: null, prompt: "cat" }
  );
  assert.equal(notified.length, 1);
  assert.match(notified[0], /Generating image/);
  stop(); // idempotent no-op
});
