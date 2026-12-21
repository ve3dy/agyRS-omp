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
  createSessionLifecycleHandlers,
  createStreamSimple,
  emptyUsage,
  ExtensionSessionStore,
  formatAccountList,
  formatAccountSwitchNotice,
  buildPulsingStatusSpans,
  buildTurnActivitySpans,
  formatAccountUsage,
  formatElapsedDuration,
  formatImageToolResult,
  formatTurnActivityWorkingMessage,
  getAgyrsArgumentCompletions,
  handleAgyrsAccountCommand,
  handleAgyrsImageCommand,
  handleAgyrsLoginCommand,
  handleAgyrsLogoutCommand,
  handleAgyrsModeCommand,
  IMAGE_LOADING_WIDGET_KEY,
  IMAGE_MESSAGE_TYPE,
  IMAGE_PULSE_FRAMES,
  isSubagentContext,
  LiveStreamPacer,
  loadCachedModelsSync,
  loadConfiguredAccountsSync,
  mapUsage,
  normalizeCachedModel,
  readImageDimensions,
  registerAgyrsCommand,
  renderNanoBananaImageNode,
  resolveSidecarBinary,
  RustBridgeClient,
  snapshotPartial,
  sniffImageMimeFromBytes,
  startImageLoadingIndicator,
  startTurnActivityMonitor,
  suggestNextAccountName,
  TURN_ACTIVITY_SHOW_DELAY_MS,
  TURN_ACTIVITY_WIDGET_KEY,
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

test("isSubagentContext distinguishes main sessions from subagents and legacy contexts", () => {
  assert.equal(isSubagentContext(undefined), false);
  assert.equal(isSubagentContext({}), false);
  assert.equal(isSubagentContext({ agent: { kind: "main", id: "main", depth: 0 } }), false);
  assert.equal(
    isSubagentContext({ agent: { kind: "sub", id: "SwiftAppScout", depth: 1, parentId: "main" } }),
    true
  );
  assert.equal(isSubagentContext({ agent: { kind: "advisor", id: "__advisor", depth: 0 } }), true);
  assert.equal(isSubagentContext({ agent: { kind: "main", id: "nested", depth: 1 } }), true);
  assert.equal(isSubagentContext({ agent: { kind: "main", id: "child", parentId: "main" } }), true);
});

test("subagent lifecycle events never shut down shared sidecar or close main/sibling sessions", async () => {
  const notifications = [];
  const requests = [];
  let shutdownCalls = 0;
  const bridge = {
    notify(cmd, payload) {
      notifications.push({ cmd, payload });
    },
    async request(cmd, payload) {
      requests.push({ cmd, payload });
      return {};
    },
    async shutdown() {
      shutdownCalls += 1;
    },
  };

  const trackedSessionIds = new Set(["sess_main", "sess_sub1", "sess_sub2"]);
  const sessionIpcCache = new Map([
    ["sess_main", { toolsSig: "a" }],
    ["sess_sub1", { toolsSig: "b" }],
    ["sess_sub2", { toolsSig: "c" }],
  ]);
  let latestCtx = null;

  const lifecycle = createSessionLifecycleHandlers({
    bridge,
    trackedSessionIds,
    sessionIpcCache,
    getLatestCtx: () => latestCtx,
    setLatestCtx: (ctx) => {
      latestCtx = ctx;
    },
    defaultCwd: () => "/tmp",
  });

  const mainCtx = {
    hasUI: true,
    cwd: "/tmp/proj",
    model: { provider: "antigravity-acp" },
    agent: { kind: "main", id: "main", depth: 0 },
    sessionManager: { getSessionId: () => "sess_main" },
  };
  const sub1Ctx = {
    hasUI: false,
    cwd: "/tmp/proj",
    model: { provider: "antigravity-acp" },
    agent: { kind: "sub", id: "SwiftAppScout", depth: 1, parentId: "main" },
    sessionManager: { getSessionId: () => "sess_sub1" },
  };
  const sub2Ctx = {
    hasUI: false,
    cwd: "/tmp/proj",
    model: { provider: "antigravity-acp" },
    agent: { kind: "sub", id: "BackendScout", depth: 1, parentId: "main" },
    sessionManager: { getSessionId: () => "sess_sub2" },
  };

  lifecycle.onSessionStart({ type: "session_start" }, mainCtx);
  assert.equal(latestCtx, mainCtx);
  assert.equal(requests.length, 1);
  assert.equal(requests[0].cmd, "warmup");

  // Subagent start/agent_start must not clobber main UI context or trigger redundant warmup.
  lifecycle.onSessionStart({ type: "session_start" }, sub1Ctx);
  lifecycle.onAgentStart({ type: "agent_start" }, sub1Ctx);
  assert.equal(latestCtx, mainCtx);
  assert.equal(requests.length, 1);

  // Subagent compaction closes ONLY sub2's session.
  lifecycle.onSessionStart({ type: "session_start" }, sub2Ctx);
  lifecycle.onSessionCompact({ type: "session_compact" }, sub2Ctx);
  assert.deepEqual(notifications, [{ cmd: "close_session", payload: { sessionId: "sess_sub2" } }]);
  assert.equal(trackedSessionIds.has("sess_main"), true);
  assert.equal(trackedSessionIds.has("sess_sub1"), true);
  assert.equal(trackedSessionIds.has("sess_sub2"), false);
  assert.equal(shutdownCalls, 0);

  // Parked subagent disposal (session_shutdown) closes ONLY sub1 and NEVER shuts down the bridge.
  await lifecycle.onSessionShutdown({ type: "session_shutdown" }, sub1Ctx);
  assert.deepEqual(notifications, [
    { cmd: "close_session", payload: { sessionId: "sess_sub2" } },
    { cmd: "close_session", payload: { sessionId: "sess_sub1" } },
  ]);
  assert.equal(trackedSessionIds.has("sess_main"), true);
  assert.equal(sessionIpcCache.has("sess_main"), true);
  assert.equal(latestCtx, mainCtx);
  assert.equal(shutdownCalls, 0);

  // Main session switch closes ONLY the previous main session, leaving any active background subagent intact.
  trackedSessionIds.add("sess_bg_sub");
  let currentMainSid = "sess_main_v2";
  const mainSwitchedCtx = {
    ...mainCtx,
    sessionManager: { getSessionId: () => currentMainSid },
  };
  lifecycle.onSessionSwitch({ type: "session_switch" }, mainSwitchedCtx);
  assert.deepEqual(notifications.at(-1), { cmd: "close_session", payload: { sessionId: "sess_main" } });
  assert.equal(trackedSessionIds.has("sess_bg_sub"), true);
  assert.equal(shutdownCalls, 0);

  // Main session shutdown tears down remaining sessions and shuts down the shared bridge.
  await lifecycle.onSessionShutdown({ type: "session_shutdown" }, mainSwitchedCtx);
  assert.equal(shutdownCalls, 1);
  assert.equal(trackedSessionIds.size, 0);
  assert.equal(latestCtx, null);
});

test("multi-main-session shutdown keeps shared bridge alive until last main session exits", async () => {
  const closed = [];
  let shutdownCalls = 0;
  const bridge = {
    notify(cmd, payload) {
      if (cmd === "close_session") closed.push(payload.sessionId);
    },
    async request() {
      return {};
    },
    async shutdown() {
      shutdownCalls += 1;
    },
  };

  const trackedSessionIds = new Set(["s1", "s2"]);
  const sessionIpcCache = new Map();
  let latestCtx = null;

  const lifecycle = createSessionLifecycleHandlers({
    bridge,
    trackedSessionIds,
    sessionIpcCache,
    getLatestCtx: () => latestCtx,
    setLatestCtx: (ctx) => {
      latestCtx = ctx;
    },
    defaultCwd: () => "/tmp",
  });

  const main1 = {
    agent: { kind: "main", id: "acp:s1", depth: 0 },
    sessionManager: { getSessionId: () => "s1" },
  };
  const main2 = {
    agent: { kind: "main", id: "acp:s2", depth: 0 },
    sessionManager: { getSessionId: () => "s2" },
  };

  lifecycle.onSessionStart({ type: "session_start" }, main1);
  lifecycle.onSessionStart({ type: "session_start" }, main2);

  await lifecycle.onSessionShutdown({ type: "session_shutdown" }, main1);
  assert.equal(shutdownCalls, 0);
  assert.deepEqual(closed, ["s1"]);
  assert.equal(trackedSessionIds.has("s2"), true);

  await lifecycle.onSessionShutdown({ type: "session_shutdown" }, main2);
  assert.equal(shutdownCalls, 1);
  assert.deepEqual(closed, ["s1", "s2"]);
});

test("legacy host session_shutdown without ctx still shuts down bridge cleanly", async () => {
  let shutdownCalls = 0;
  const closed = [];
  const bridge = {
    notify(cmd, payload) {
      if (cmd === "close_session") closed.push(payload.sessionId);
    },
    async request() {
      return {};
    },
    async shutdown() {
      shutdownCalls += 1;
    },
  };
  const trackedSessionIds = new Set(["legacy_s1"]);
  const lifecycle = createSessionLifecycleHandlers({
    bridge,
    trackedSessionIds,
    sessionIpcCache: new Map(),
    getLatestCtx: () => null,
    setLatestCtx: () => {},
    defaultCwd: () => "/tmp",
  });

  await lifecycle.onSessionShutdown({ type: "session_shutdown" }, undefined);
  assert.deepEqual(closed, ["legacy_s1"]);
  assert.equal(shutdownCalls, 1);
});

test(
  "in-flight main turn survives parked subagent session_shutdown end-to-end",
  { skip: process.platform === "win32" },
  async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-omp-subagent-shutdown-"));
    const prevStateDir = process.env.AGYRS_OMP_STATE_DIR;
    const prevBin = process.env.AGYRS_OMP_BIN;
    try {
      fs.writeFileSync(
        path.join(tmpDir, "models-cache.json"),
        JSON.stringify({ schemaVersion: 1, models: [{ id: "gemini-4-neon", name: "Gemini 4 Neon" }] })
      );
      const logFile = path.join(tmpDir, "ipc-log.jsonl");
      const fakeSidecar = path.join(tmpDir, "fake-agyrs-omp");
      fs.writeFileSync(
        fakeSidecar,
        `#!${process.execPath}
const fs = require("node:fs");
const readline = require("node:readline");
const logFile = ${JSON.stringify(logFile)};
let activeMainTurnId = null;
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", (line) => {
  const msg = JSON.parse(line);
  fs.appendFileSync(logFile, JSON.stringify(msg) + "\\n");
  if (msg.cmd === "start_turn") {
    const turnId = msg.params.turnId;
    const sessionId = msg.params.sessionId;
    process.stdout.write(JSON.stringify({ reqId: msg.reqId, ok: true, result: { turnId, started: true } }) + "\\n");
    if (sessionId === "sess_sub_parked") {
      process.stdout.write(JSON.stringify({ event: "turn_event", payload: { kind: "text_delta", turn_id: turnId, delta: "scout done" } }) + "\\n");
      process.stdout.write(JSON.stringify({ event: "turn_event", payload: { kind: "done", turn_id: turnId, stop_reason: "stop", usage: {} } }) + "\\n");
    } else {
      activeMainTurnId = turnId;
      process.stdout.write(JSON.stringify({ event: "turn_event", payload: { kind: "thinking_delta", turn_id: turnId, delta: "still working..." } }) + "\\n");
    }
  } else if (msg.cmd === "close_session") {
    if (msg.sessionId === "sess_sub_parked" && activeMainTurnId) {
      const tid = activeMainTurnId;
      activeMainTurnId = null;
      process.stdout.write(JSON.stringify({ event: "turn_event", payload: { kind: "text_delta", turn_id: tid, delta: "main completed" } }) + "\\n");
      process.stdout.write(JSON.stringify({ event: "turn_event", payload: { kind: "done", turn_id: tid, stop_reason: "stop", usage: {} } }) + "\\n");
    }
  } else if (msg.cmd === "shutdown") {
    if (activeMainTurnId) {
      process.stdout.write(JSON.stringify({ event: "turn_event", payload: { kind: "error", turn_id: activeMainTurnId, message: "Aborted", aborted: true } }) + "\\n");
      activeMainTurnId = null;
    }
    if (msg.reqId !== undefined) {
      process.stdout.write(JSON.stringify({ reqId: msg.reqId, ok: true, result: {} }) + "\\n");
    }
    process.exit(0);
  }
});
`,
        { mode: 0o755 }
      );

      process.env.AGYRS_OMP_STATE_DIR = tmpDir;
      process.env.AGYRS_OMP_BIN = fakeSidecar;

      let providerDef = null;
      const handlers = new Map();
      await agyrsOmpExtension({
        registerProvider(_id, def) {
          providerDef = def;
        },
        registerCommand() {},
        on(ev, fn) {
          handlers.set(ev, fn);
        },
      });

      const model = { id: "gemini-4-neon", api: "antigravity-acp-v1", provider: "antigravity-acp" };
      const mainCtx = {
        hasUI: true,
        agent: { kind: "main", id: "main", depth: 0 },
        sessionManager: { getSessionId: () => "sess_main" },
      };
      const subCtx = {
        hasUI: false,
        agent: { kind: "sub", id: "SwiftAppScout", depth: 1, parentId: "main" },
        sessionManager: { getSessionId: () => "sess_sub_parked" },
      };

      handlers.get("session_start")({ type: "session_start" }, mainCtx);
      handlers.get("session_start")({ type: "session_start" }, subCtx);

      // 1. Subagent runs and finishes its turn.
      const subStream = providerDef.streamSimple(
        model,
        { messages: [{ role: "user", content: "scout" }] },
        { sessionId: "sess_sub_parked" }
      );
      const subResult = await subStream.result();
      assert.equal(subResult.stopReason, "stop");

      // 2. Main session starts a turn and receives a thinking delta (mid-turn).
      const mainStream = providerDef.streamSimple(
        model,
        { messages: [{ role: "user", content: "main work" }] },
        { sessionId: "sess_main" }
      );
      const iter = mainStream[Symbol.asyncIterator]();
      const firstEv = await iter.next();
      assert.equal(firstEv.value.type, "start");
      const secondEv = await iter.next();
      assert.equal(secondEv.value.type, "thinking_start");

      // 3. Parked subagent is disposed while main turn is still in flight.
      await handlers.get("session_shutdown")({ type: "session_shutdown" }, subCtx);

      // 4. Main turn MUST finish normally, NOT abort!
      const mainResult = await mainStream.result();
      assert.equal(mainResult.stopReason, "stop");
      assert.equal(mainResult.errorMessage, undefined);
      assert.ok(mainResult.content.some((b) => b.type === "text" && b.text === "main completed"));

      // 5. Main session exits cleanly and shuts down the sidecar.
      await handlers.get("session_shutdown")({ type: "session_shutdown" }, mainCtx);
      const cmds = fs
        .readFileSync(logFile, "utf8")
        .trim()
        .split("\n")
        .map((l) => JSON.parse(l));
      const closeCmds = cmds.filter((c) => c.cmd === "close_session").map((c) => c.sessionId);
      assert.ok(closeCmds.includes("sess_sub_parked"));
      assert.equal(cmds.filter((c) => c.cmd === "shutdown").length, 1);
    } finally {
      if (prevStateDir === undefined) delete process.env.AGYRS_OMP_STATE_DIR;
      else process.env.AGYRS_OMP_STATE_DIR = prevStateDir;
      if (prevBin === undefined) delete process.env.AGYRS_OMP_BIN;
      else process.env.AGYRS_OMP_BIN = prevBin;
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  }
);

test("buildTurnActivitySpans and formatTurnActivityWorkingMessage keep calm phase copy with human-readable elapsed durations", () => {
  const baseNow = 100_000;
  assert.equal(TURN_ACTIVITY_SHOW_DELAY_MS, 4000);

  // Before elapsedAfterMs (15s): calm copy with no stopwatch.
  const connecting = buildTurnActivitySpans({
    frameIndex: 2,
    phase: "connecting",
    silentSinceMs: baseNow - 8_000,
    now: baseNow,
  });
  assert.equal(connecting[0].t, IMAGE_PULSE_FRAMES[2].glyph);
  assert.equal(connecting[1].s, "muted");
  assert.equal(connecting.map((s) => s.t).join(""), `${IMAGE_PULSE_FRAMES[2].glyph} Thinking…`);

  // After elapsedAfterMs (15s): shows subtle elapsed seconds.
  const postStream = buildTurnActivitySpans({
    frameIndex: 3,
    phase: "post_stream",
    silentSinceMs: baseNow - 19_000,
    now: baseNow,
  });
  assert.equal(postStream[1].s, "muted");
  assert.equal(
    postStream.map((s) => s.t).join(""),
    `${IMAGE_PULSE_FRAMES[3].glyph} Preparing tool call (19s)…`
  );

  // Long wait (>= 90s): stays calm (never "Still working", never "Esc to cancel") with human-readable duration.
  const longWait = buildTurnActivitySpans({
    frameIndex: 1,
    phase: "post_stream",
    silentSinceMs: baseNow - 95_000,
    now: baseNow,
  });
  assert.equal(longWait[0].s, "dim");
  assert.equal(longWait[1].s, "muted");
  const longWaitText = longWait.map((s) => s.t).join("");
  assert.equal(longWaitText, `${IMAGE_PULSE_FRAMES[1].glyph} Preparing tool call (1m 35s)…`);
  assert.doesNotMatch(longWaitText, /Still working|Esc to cancel/);

  assert.equal(
    formatTurnActivityWorkingMessage({ phase: "connecting", silentSinceMs: baseNow - 12_000, now: baseNow }),
    "Thinking…"
  );
  assert.equal(
    formatTurnActivityWorkingMessage({ phase: "post_stream", silentSinceMs: baseNow - 8_000, now: baseNow }),
    "Preparing tool call…"
  );
  assert.equal(
    formatTurnActivityWorkingMessage({ phase: "post_stream", toolName: "write", silentSinceMs: baseNow - 8_000, now: baseNow }),
    "Preparing write…"
  );
  assert.equal(
    formatTurnActivityWorkingMessage({ phase: "post_stream", toolName: "write", silentSinceMs: baseNow - 95_000, now: baseNow }),
    "Preparing write (1m 35s)…"
  );
  assert.equal(
    formatTurnActivityWorkingMessage({ phase: "post_stream", silentSinceMs: baseNow - 19_000, now: baseNow }),
    "Preparing tool call (19s)…"
  );
  assert.equal(
    formatTurnActivityWorkingMessage({ phase: "connecting", silentSinceMs: baseNow - 95_000, now: baseNow }),
    "Thinking (1m 35s)…"
  );
  assert.equal(
    formatTurnActivityWorkingMessage({ phase: "retrying", silentSinceMs: baseNow - 8_000, now: baseNow }),
    "Reconnecting…"
  );
  assert.equal(
    formatTurnActivityWorkingMessage({ phase: "retrying", silentSinceMs: baseNow - 95_000, now: baseNow }),
    "Reconnecting (1m 35s)…"
  );
});

test("startTurnActivityMonitor prefers single native working line, falls back to widget, and guards overlapping tokens", async () => {
  const widgetCalls = [];
  const workingCalls = [];
  const mockHostTui = {
    tui: {
      signal(initial) {
        let value = initial;
        const fn = () => value;
        fn.set = (next) => {
          value = next;
        };
        return fn;
      },
      jsx(kind, props) {
        return { kind, props };
      },
      onCleanup() {},
    },
  };
  const ctx = {
    hasUI: true,
    ui: {
      setWidget: (key, value, opts) => widgetCalls.push({ key, value, opts }),
      setWorkingMessage: (msg) => workingCalls.push(msg),
    },
  };

  // Fast turn: stopped before connectingDelayMs -> zero UI noise.
  const fast = startTurnActivityMonitor(ctx, {
    hostTui: mockHostTui,
    showDelayMs: 25,
    connectingDelayMs: 60,
  });
  fast.stop();
  await new Promise((r) => setTimeout(r, 80));
  assert.equal(widgetCalls.length, 0);
  assert.equal(workingCalls.length, 0);

  // When setWorkingMessage is available: single native line only (no duplicate widget).
  const monitor = startTurnActivityMonitor(ctx, {
    hostTui: mockHostTui,
    showDelayMs: 20,
    connectingDelayMs: 35,
  });
  await new Promise((r) => setTimeout(r, 55));
  assert.equal(widgetCalls.length, 0);
  assert.deepEqual(workingCalls, ["Thinking…"]);

  // Stream activity resumes -> resets working message.
  monitor.noteActivity("post_stream");
  assert.equal(workingCalls[workingCalls.length - 1], undefined);

  // Silent again while generating tool payloads -> re-shows faster (showDelayMs) with Preparing tool call….
  await new Promise((r) => setTimeout(r, 40));
  assert.equal(widgetCalls.length, 0);
  assert.equal(workingCalls[workingCalls.length - 1], "Preparing tool call…");

  // Immediate tool_call progress displays tool name, and nameless follow-up updates preserve it.
  monitor.noteActivity("post_stream", { toolName: "bash", immediate: true });
  assert.equal(workingCalls[workingCalls.length - 1], "Preparing bash…");
  monitor.noteActivity("post_stream", { toolName: null, immediate: true });
  assert.equal(workingCalls[workingCalls.length - 1], "Preparing bash…");

  // Newer monitor takes ownership; stopping the older monitor must NOT clear the newer working message.
  const newer = startTurnActivityMonitor(ctx, {
    hostTui: mockHostTui,
    showDelayMs: 15,
    connectingDelayMs: 15,
  });
  await new Promise((r) => setTimeout(r, 35));
  const callsBeforeOldStop = workingCalls.length;
  monitor.stop();
  assert.equal(workingCalls.length, callsBeforeOldStop);

  newer.stop();
  assert.equal(workingCalls[workingCalls.length - 1], undefined);

  // Fallback when setWorkingMessage is unavailable -> mounts widget and clears on stop.
  const widgetOnlyCtx = {
    hasUI: true,
    ui: {
      setWidget: (key, value, opts) => widgetCalls.push({ key, value, opts }),
    },
  };
  const fallback = startTurnActivityMonitor(widgetOnlyCtx, {
    hostTui: mockHostTui,
    showDelayMs: 15,
    connectingDelayMs: 20,
    pulseIntervalMs: 15,
  });
  await new Promise((r) => setTimeout(r, 40));
  assert.equal(widgetCalls.length, 1);
  assert.equal(widgetCalls[0].key, TURN_ACTIVITY_WIDGET_KEY);
  assert.equal(widgetCalls[0].opts?.placement, "aboveEditor");
  assert.match(widgetCalls[0].value().props.spans().map((s) => s.t).join(""), /Thinking…/);
  fallback.stop();
  assert.equal(widgetCalls[widgetCalls.length - 1].value, undefined);

  // Non-UI context is a no-op.
  const headless = startTurnActivityMonitor(
    { hasUI: false, ui: ctx.ui },
    { showDelayMs: 10, connectingDelayMs: 10 }
  );
  await new Promise((r) => setTimeout(r, 25));
  headless.stop();
});

test(
  "streamSimple avoids synthetic toolcall_delta burst and preserves accurate ttft on tool-only vs thinking+tool turns",
  { skip: process.platform === "win32" },
  async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-omp-stream-accuracy-"));
    const fakeBin = path.join(tmpDir, "fake-agyrs-omp");
    const fakeScript = `#!${process.execPath}
const readline = require("node:readline");
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  if (req.cmd === "start_turn") {
    const turnId = req.params.turnId;
    const mode = req.params.messages?.[0]?.content || "";
    process.stdout.write(JSON.stringify({ reqId: req.reqId, ok: true, result: { turnId, started: true } }) + "\\n");
    if (mode === "tool_only") {
      setTimeout(() => {
        const bigContent = "x".repeat(40000);
        process.stdout.write(JSON.stringify({
          event: "turn_event",
          payload: {
            kind: "tool_call",
            turn_id: turnId,
            id: "call_1",
            name: "write",
            arguments: { path: "big.tsx", content: bigContent },
          },
        }) + "\\n");
        process.stdout.write(JSON.stringify({
          event: "turn_event",
          payload: {
            kind: "done",
            turn_id: turnId,
            stop_reason: "toolUse",
            usage: { inputTokens: 1000, outputTokens: 10000, cachedReadTokens: 0, cachedWriteTokens: 0, thoughtTokens: 0, totalTokens: 11000 },
          },
        }) + "\\n");
      }, 30);
    } else {
      setTimeout(() => {
        process.stdout.write(JSON.stringify({
          event: "turn_event",
          payload: {
            kind: "thinking_delta",
            turn_id: turnId,
            delta: "Planning big file...",
          },
        }) + "\\n");
      }, 15);
      setTimeout(() => {
        process.stdout.write(JSON.stringify({
          event: "turn_event",
          payload: {
            kind: "tool_call",
            turn_id: turnId,
            id: "call_2",
            name: "write",
            arguments: { path: "app.tsx", content: "export const App = () => null;" },
          },
        }) + "\\n");
        process.stdout.write(JSON.stringify({
          event: "turn_event",
          payload: {
            kind: "done",
            turn_id: turnId,
            stop_reason: "toolUse",
            usage: { inputTokens: 1200, outputTokens: 5000, cachedReadTokens: 0, cachedWriteTokens: 0, thoughtTokens: 400, totalTokens: 6200 },
          },
        }) + "\\n");
      }, 45);
    }
  } else if (req.cmd === "shutdown") {
    if (req.reqId !== undefined) {
      process.stdout.write(JSON.stringify({ reqId: req.reqId, ok: true, result: {} }) + "\\n");
    }
    process.exit(0);
  } else if (req.reqId !== undefined) {
    process.stdout.write(JSON.stringify({ reqId: req.reqId, ok: true, result: {} }) + "\\n");
  }
});
`;
    fs.writeFileSync(fakeBin, fakeScript, { mode: 0o755 });
    fs.writeFileSync(
      path.join(tmpDir, "models-cache.json"),
      JSON.stringify({
        schemaVersion: 1,
        models: [{ id: "gemini-4-neon", name: "Gemini Neon", efforts: ["high"], contextWindow: 1048576, maxTokens: 65536, reasoning: true, supportsImages: true }],
      })
    );

    const prevStateDir = process.env.AGYRS_OMP_STATE_DIR;
    const prevBin = process.env.AGYRS_OMP_BIN;
    process.env.AGYRS_OMP_STATE_DIR = tmpDir;
    process.env.AGYRS_OMP_BIN = fakeBin;

    try {
      let providerDef = null;
      const handlers = new Map();
      await agyrsOmpExtension({
        cwd: tmpDir,
        registerProvider(_id, def) {
          providerDef = def;
        },
        registerCommand() {},
        on(name, fn) {
          handlers.set(name, fn);
        },
      });

      const model = { id: "gemini-4-neon", api: "antigravity-acp-v1", provider: "antigravity-acp" };
      const mainCtx = {
        hasUI: true,
        agent: { kind: "main", id: "main", depth: 0 },
        sessionManager: { getSessionId: () => "sess_main_acc" },
        ui: { setWidget() {}, setWorkingMessage() {} },
      };
      handlers.get("session_start")({ type: "session_start" }, mainCtx);

      // 1. Tool-only turn (no streamed thinking/text before buffered tool_call):
      const toolOnlyEvents = [];
      const s1 = providerDef.streamSimple(
        model,
        { messages: [{ role: "user", content: "tool_only" }] },
        { sessionId: "sess_main_acc" }
      );
      for await (const ev of s1) {
        toolOnlyEvents.push(ev);
      }
      const r1 = await s1.result();
      assert.equal(toolOnlyEvents.some((e) => e.type === "toolcall_delta"), false);
      const tcEnd1 = toolOnlyEvents.find((e) => e.type === "toolcall_end");
      assert.ok(tcEnd1);
      assert.equal(tcEnd1.toolCall.name, "write");
      assert.equal(tcEnd1.toolCall.arguments.path, "big.tsx");
      assert.equal(tcEnd1.toolCall.arguments.content.length, 40000);
      // TTFT stays unset on buffered tool-only turns so OMP does not divide by (duration - ttft) ~= 0ms.
      assert.equal(r1.ttft, undefined);
      assert.ok(r1.duration >= 20);
      assert.equal(r1.usage.output, 10000);

      // 2. Thinking + buffered tool turn:
      const thinkingToolEvents = [];
      const s2 = providerDef.streamSimple(
        model,
        { messages: [{ role: "user", content: "thinking_then_tool" }] },
        { sessionId: "sess_main_acc" }
      );
      for await (const ev of s2) {
        thinkingToolEvents.push(ev);
      }
      const r2 = await s2.result();
      assert.equal(thinkingToolEvents.some((e) => e.type === "toolcall_delta"), false);
      assert.ok(thinkingToolEvents.some((e) => e.type === "thinking_delta"));
      assert.ok(thinkingToolEvents.some((e) => e.type === "toolcall_end"));
      assert.equal(typeof r2.ttft, "number");
      assert.ok(r2.ttft < r2.duration, `expected ttft (${r2.ttft}) < duration (${r2.duration})`);
      assert.equal(r2.usage.output, 5000);
      assert.equal(r2.usage.reasoningTokens, 400);

      await handlers.get("session_shutdown")({ type: "session_shutdown" }, mainCtx);
    } finally {
      if (prevStateDir === undefined) delete process.env.AGYRS_OMP_STATE_DIR;
      else process.env.AGYRS_OMP_STATE_DIR = prevStateDir;
      if (prevBin === undefined) delete process.env.AGYRS_OMP_BIN;
      else process.env.AGYRS_OMP_BIN = prevBin;
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  }
);

test("formatElapsedDuration formats seconds, minutes, and hours cleanly", () => {
  assert.equal(formatElapsedDuration(0), "0s");
  assert.equal(formatElapsedDuration(-500), "0s");
  assert.equal(formatElapsedDuration(45_200), "45s");
  assert.equal(formatElapsedDuration(60_000), "1m");
  assert.equal(formatElapsedDuration(95_000), "1m 35s");
  assert.equal(formatElapsedDuration(3_600_000), "1h");
  assert.equal(formatElapsedDuration(3_720_000), "1h 2m");
});

test("buildToolsSignature detects parameter schema changes even when name and description match", () => {
  const toolV1 = [
    {
      name: "read",
      description: "Read file",
      parameters: { type: "object", properties: { path: { type: "string" } } },
    },
  ];
  const toolV2 = [
    {
      name: "read",
      description: "Read file",
      parameters: {
        type: "object",
        properties: { path: { type: "string" }, encoding: { type: "string" } },
      },
    },
  ];
  const toolReordered = [
    {
      name: "read",
      description: "Read file",
      parameters: { properties: { path: { type: "string" } }, type: "object" },
    },
  ];
  assert.notEqual(buildToolsSignature(toolV1), buildToolsSignature(toolV2));
  assert.equal(buildToolsSignature(toolV1), buildToolsSignature(toolReordered));

  const listAB = [
    { name: "read", description: "Read", parameters: { type: "object", properties: { path: { type: "string" } } } },
    { name: "bash", description: "Run", parameters: { type: "object", properties: { command: { type: "string" } } } },
  ];
  const listBA = [listAB[1], listAB[0]];
  assert.equal(buildToolsSignature(listAB), buildToolsSignature(listBA));
});

test("LiveStreamPacer emits first slice immediately, preserves surrogate pairs, and flushes cleanly", (t) => {
  const hasMockTimers = Boolean(t.mock?.timers?.enable);
  if (hasMockTimers) {
    t.mock.timers.enable({ apis: ["setInterval"] });
  }
  const emitted = [];
  const pacer = new LiveStreamPacer({
    onEmit(kind, chunk) {
      emitted.push({ kind, chunk });
    },
    paceIntervalMs: 5,
    minChunkChars: 4,
    targetDrainTicks: 4,
  });

  // Large burst with emoji surrogate pairs
  const payload = "Hello world! 🚀✨ This is a paced streaming burst.";
  pacer.push("text", payload);
  // First slice emitted synchronously for zero TTFT delay
  assert.equal(emitted.length, 1);
  assert.ok(pacer.pendingLength > 0);

  // Deterministically drain remaining text slices via mocked timers (or direct ticks on Node 18)
  if (hasMockTimers) {
    t.mock.timers.tick(50);
  } else {
    while (pacer.pendingLength > 0) {
      pacer._emitSlice();
    }
  }
  assert.ok(emitted.length > 1);
  assert.equal(pacer.pendingLength, 0);

  // Kind switch flushes pending text before emitting thinking
  const secondBurst = " Trailing burst.";
  pacer.push("text", secondBurst);
  pacer.push("thinking", "Switching to thinking");
  pacer.flush();
  assert.equal(pacer.pendingLength, 0);

  const joinedText = emitted
    .filter((e) => e.kind === "text")
    .map((e) => e.chunk)
    .join("");
  const joinedThinking = emitted
    .filter((e) => e.kind === "thinking")
    .map((e) => e.chunk)
    .join("");
  assert.equal(joinedText, payload + secondBurst);
  assert.equal(joinedThinking, "Switching to thinking");

  // Verify no emitted chunk ends with an unpaired high surrogate
  for (const { chunk } of emitted) {
    const last = chunk.charCodeAt(chunk.length - 1);
    assert.ok(last < 0xd800 || last > 0xdbff, `unpaired high surrogate in chunk: ${JSON.stringify(chunk)}`);
  }
});

test("ExtensionSessionStore isolates state between instances and bounds blob cache", () => {
  const storeA = new ExtensionSessionStore();
  const storeB = new ExtensionSessionStore();
  storeA.trackedSessionIds.add("sess_a");
  storeA.setBoundedBlobCache("k1", { data: "1" }, 2);
  storeA.setBoundedBlobCache("k2", { data: "2" }, 2);
  storeA.setBoundedBlobCache("k3", { data: "3" }, 2);

  assert.equal(storeB.trackedSessionIds.size, 0);
  assert.equal(storeA.getBlobCache("k1"), undefined);
  assert.deepEqual(storeA.getBlobCache("k2"), { data: "2" });
  assert.deepEqual(storeA.getBlobCache("k3"), { data: "3" });
  assert.notEqual(storeA.nextTurnId("t"), storeA.nextTurnId("t"));
});

test(
  "streamSimple updates turn activity working message on turn_progress events",
  { skip: process.platform === "win32" },
  async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-omp-progress-"));
    const fakeBin = path.join(tmpDir, "fake-agyrs-omp");
    const fakeScript = `#!${process.execPath}
const readline = require("node:readline");
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  if (req.cmd === "start_turn") {
    const turnId = req.params.turnId;
    process.stdout.write(JSON.stringify({ reqId: req.reqId, ok: true, result: { turnId, started: true } }) + "\\n");
    setTimeout(() => {
      process.stdout.write(JSON.stringify({
        event: "turn_event",
        payload: {
          kind: "turn_progress",
          turn_id: turnId,
          phase: "tool_call",
          tool_name: "write",
        },
      }) + "\\n");
    }, 10);
    setTimeout(() => {
      process.stdout.write(JSON.stringify({
        event: "turn_event",
        payload: {
          kind: "turn_progress",
          turn_id: turnId,
          phase: "retrying",
        },
      }) + "\\n");
    }, 25);
    setTimeout(() => {
      process.stdout.write(JSON.stringify({
        event: "turn_event",
        payload: {
          kind: "text_delta",
          turn_id: turnId,
          delta: "Done.",
        },
      }) + "\\n");
      process.stdout.write(JSON.stringify({
        event: "turn_event",
        payload: {
          kind: "done",
          turn_id: turnId,
          stop_reason: "stop",
          usage: { inputTokens: 10, outputTokens: 2, cachedReadTokens: 0, cachedWriteTokens: 0, thoughtTokens: 0, totalTokens: 12 },
        },
      }) + "\\n");
    }, 40);
  } else if (req.cmd === "shutdown") {
    process.stdout.write(JSON.stringify({ reqId: req.reqId, ok: true, result: {} }) + "\\n");
    process.exit(0);
  } else {
    process.stdout.write(JSON.stringify({ reqId: req.reqId, ok: true, result: {} }) + "\\n");
  }
});
`;
    fs.writeFileSync(fakeBin, fakeScript, { mode: 0o755 });
    const prevStateDir = process.env.AGYRS_OMP_STATE_DIR;
    const prevBin = process.env.AGYRS_OMP_BIN;
    process.env.AGYRS_OMP_STATE_DIR = tmpDir;
    process.env.AGYRS_OMP_BIN = fakeBin;
    const handlers = new Map();

    try {
      let providerConfig = null;
      const workingMessages = [];
      const pi = {
        cwd: tmpDir,
        registerProvider(_id, cfg) {
          providerConfig = cfg;
        },
        registerTool() {},
        registerCommand() {},
        registerMessageRenderer() {},
        on(name, fn) {
          handlers.set(name, fn);
        },
      };

      await agyrsOmpExtension(pi);
      const mainCtx = {
        cwd: tmpDir,
        hasUI: true,
        sessionManager: { getSessionId: () => "sess_progress_1" },
        ui: {
          setWorkingMessage(msg) {
            workingMessages.push(msg);
          },
          notify() {},
        },
      };
      await handlers.get("session_start")({ type: "session_start" }, mainCtx);

      const stream = providerConfig.streamSimple(
        { id: "gemini-4-neon", provider: "antigravity-acp", api: "antigravity-acp-v1" },
        { messages: [{ role: "user", content: "hello" }] },
        { sessionId: "sess_progress_1" }
      );
      for await (const _ev of stream) {
        // drain
      }
      const res = await stream.result();
      assert.equal(res.stopReason, "stop");
      assert.ok(
        workingMessages.some((m) => m === "Preparing write…"),
        `expected 'Preparing write…' in ${JSON.stringify(workingMessages)}`
      );
      assert.ok(
        workingMessages.some((m) => m === "Reconnecting…"),
        `expected 'Reconnecting…' in ${JSON.stringify(workingMessages)}`
      );
      assert.equal(workingMessages[workingMessages.length - 1], undefined);
    } finally {
      if (handlers.has("session_shutdown")) {
        await handlers.get("session_shutdown")({ type: "session_shutdown" }, {
          cwd: tmpDir,
          hasUI: true,
          sessionManager: { getSessionId: () => "sess_progress_1" },
          ui: { setWorkingMessage() {}, notify() {} },
        });
      }
      if (prevStateDir === undefined) delete process.env.AGYRS_OMP_STATE_DIR;
      else process.env.AGYRS_OMP_STATE_DIR = prevStateDir;
      if (prevBin === undefined) delete process.env.AGYRS_OMP_BIN;
      else process.env.AGYRS_OMP_BIN = prevBin;
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  }
);

test("RustBridgeClient.shutdown() rejects in-flight requests and notifies active turn listeners", async () => {
  const bridge = new RustBridgeClient();
  let killedSignal = null;
  let rlClosed = false;
  const fakeChild = {
    exitCode: null,
    killed: false,
    stdin: {
      destroyed: false,
      write(_line, cb) {
        if (cb) cb(null);
      },
    },
    kill(sig) {
      killedSignal = sig;
      this.killed = true;
    },
  };
  bridge._proc = fakeChild;
  bridge._rl = {
    close() {
      rlClosed = true;
    },
  };

  // Override request("shutdown") so shutdown completes immediately without waiting 1500ms
  const origRequest = bridge.request.bind(bridge);
  bridge.request = (cmd, payload) => {
    if (cmd === "shutdown") return Promise.resolve({ ok: true });
    return origRequest(cmd, payload);
  };

  const inFlight = origRequest("doctor", {});
  const turnErrors = [];
  bridge.onTurn("turn_hang", (ev) => turnErrors.push(ev));

  await bridge.shutdown();

  await assert.rejects(inFlight, /Antigravity ACP bridge shut down/);
  assert.equal(turnErrors.length, 1);
  assert.equal(turnErrors[0].kind, "error");
  assert.match(turnErrors[0].message, /shut down/);
  assert.equal(killedSignal, "SIGTERM");
  assert.equal(rlClosed, true);
  assert.equal(bridge._proc, null);
});

test("subagent /agyrs command invocation does not overwrite main store.latestCtx", async () => {
  const store = new ExtensionSessionStore();
  const mainCtx = {
    hasUI: true,
    agent: { kind: "main", id: "main", depth: 0 },
    ui: { notify() {} },
  };
  const subCtx = {
    hasUI: true,
    agent: { kind: "sub", id: "worker-1", depth: 1, parentId: "main" },
    ui: { notify() {} },
  };
  store.setLatestCtx(mainCtx);

  let registeredHandler = null;
  const pi = {
    cwd: process.cwd(),
    registerCommand(_name, def) {
      registeredHandler = def.handler;
    },
  };
  const bridge = {
    async request(cmd) {
      if (cmd === "doctor") {
        return {
          agentInfo: { name: "Antigravity ACP", version: "1.0" },
          activeAccount: "default",
          modelCount: 1,
          toolMode: "bridged",
          permissionMode: "yolo",
          dangerouslySkipPermissions: false,
          isolateGeminiDir: true,
          activeSessions: 0,
          nanoBanana: { via: "acp", dispatcherModel: "gemini" },
        };
      }
      return {};
    },
  };

  registerAgyrsCommand({
    pi,
    bridge,
    store,
    hostTui: null,
    registerWithModels() {},
    handleAuthOrPoolChanged() {},
  });

  await registeredHandler("doctor", subCtx);
  assert.equal(store.latestCtx, mainCtx);
});

test("start_turn RPC rejection frames start, closes open blocks, emits error, and closes ephemeral session", async () => {
  const store = new ExtensionSessionStore();
  const notifications = [];
  const turnListeners = new Map();
  let rejectStartTurn;
  const bridge = {
    onTurn(turnId, fn) {
      turnListeners.set(turnId, fn);
    },
    offTurn(turnId) {
      turnListeners.delete(turnId);
    },
    notify(cmd, payload) {
      notifications.push({ cmd, payload });
    },
    request(cmd) {
      if (cmd === "start_turn") {
        return new Promise((_resolve, reject) => {
          rejectStartTurn = reject;
        });
      }
      return Promise.resolve({});
    },
  };

  const streamSimple = createStreamSimple({
    bridge,
    store,
    pi: { cwd: process.cwd() },
    hostTui: null,
  });

  const stream = streamSimple(
    { id: "gemini-4-neon", provider: "antigravity-acp", api: "antigravity-acp-v1" },
    { messages: [{ role: "user", content: "hi" }] },
    {} // no sessionId -> ephemeral session
  );

  // Emit a partial text block before start_turn rejects
  const [[turnId, listener]] = [...turnListeners.entries()];
  listener({ kind: "text_delta", turn_id: turnId, delta: "partial" });
  rejectStartTurn(new Error("rpc transport failed"));

  const events = [];
  for await (const ev of stream) {
    events.push(ev.type);
  }
  const finalMsg = await stream.result();

  assert.equal(events[0], "start");
  assert.equal(events[1], "text_start");
  assert.ok(events.includes("text_delta"));
  assert.equal(events.at(-2), "text_end");
  assert.equal(events.at(-1), "error");
  assert.equal(finalMsg.content[0]?.text, "partial");
  assert.equal(finalMsg.stopReason, "error");
  assert.match(finalMsg.errorMessage, /rpc transport failed/);
  assert.equal(turnListeners.size, 0);
  assert.ok(
    notifications.some((n) => n.cmd === "close_session" && typeof n.payload?.sessionId === "string"),
    "expected ephemeral session to be closed on start_turn rejection"
  );
});

test("buildToolsSignature normalizes undefined in arrays, default parameters, and circular references", () => {
  // Omitted parameters equals explicit { type: "object", properties: {} }
  const sigOmitted = buildToolsSignature([{ name: "ping", description: "Ping" }]);
  const sigExplicit = buildToolsSignature([
    { name: "ping", description: "Ping", parameters: { type: "object", properties: {} } },
  ]);
  assert.equal(sigOmitted, sigExplicit);

  // undefined in arrays normalizes to null (matching JSON.stringify)
  const sigUndef = buildToolsSignature([
    { name: "arr", parameters: { enum: [undefined, "a"] } },
  ]);
  const sigNull = buildToolsSignature([
    { name: "arr", parameters: { enum: [null, "a"] } },
  ]);
  assert.equal(sigUndef, sigNull);

  // Circular object in parameters does not throw
  const circular = { type: "object", properties: {} };
  circular.self = circular;
  const circularArr = [];
  circularArr.push(circularArr);
  circular.arr = circularArr;
  const sigCircular = buildToolsSignature([{ name: "cyc", parameters: circular }]);
  assert.match(sigCircular, /^1:[0-9a-f]{64}$/);
});

test("ExtensionSessionStore queues early update_status notice and delivers it once main UI attaches", () => {
  const store = new ExtensionSessionStore();
  const notices = [];

  store.pendingUpdateNotice = "Updated agyrs-omp v0.2.0 -> v0.2.1 in the background. Restart OMP to use the new version.";

  // Subagent ctx must NOT consume or flush the main UI update notice.
  store.setLatestCtx({
    agent: { kind: "subagent", depth: 1, id: "sub-1" },
    ui: { notify: (msg) => notices.push(`sub:${msg}`) },
  });
  assert.equal(notices.length, 0);
  assert.equal(store.notifiedUpdate, false);

  // Main UI ctx flushes the pending notice exactly once.
  const mainCtx = {
    agent: { kind: "main", depth: 0, id: "main-1" },
    ui: { notify: (msg) => notices.push(msg) },
  };
  store.setLatestCtx(mainCtx);
  store.setLatestCtx(mainCtx);
  assert.equal(notices.length, 1);
  assert.match(notices[0], /Updated agyrs-omp v0\.2\.0 -> v0\.2\.1/);
  assert.equal(store.notifiedUpdate, true);
  assert.equal(store.pendingUpdateNotice, null);
});

test("/agyrs doctor surfaces report.ok === false errors instead of reporting OK", async () => {
  const store = new ExtensionSessionStore();
  let registeredHandler = null;
  const notices = [];

  registerAgyrsCommand({
    pi: {
      cwd: process.cwd(),
      registerCommand(_name, def) {
        registeredHandler = def.handler;
      },
    },
    bridge: {
      async request(cmd) {
        if (cmd === "doctor") {
          return {
            ok: false,
            error: "Could not find `agy` binary in PATH",
            agyBin: "not-found",
            activeAccount: "default",
            accountCount: 2,
            enabledAccountCount: 2,
            autoFailover: true,
            toolMode: "bridged",
            permissionMode: "yolo",
            dangerouslySkipPermissions: true,
            isolateGeminiDir: true,
            activeSessions: 0,
          };
        }
        return {};
      },
    },
    store,
    hostTui: null,
    registerWithModels() {},
    handleAuthOrPoolChanged() {},
  });

  await registeredHandler("doctor", {
    hasUI: true,
    ui: { notify: (msg) => notices.push(msg) },
  });
  assert.equal(notices.length, 1);
  assert.match(notices[0], /^agyrs-omp ERROR: Could not find `agy` binary in PATH/);
  assert.doesNotMatch(notices[0], /agyrs-omp OK/);
  assert.doesNotMatch(notices[0], /undefined/);
});

test("handleAgyrsLogoutCommand surfaces warnings, resolveSidecarBinary rejects directories, and buildOmpUsageReport hides standby when failover is off", async () => {
  // 1. `/agyrs logout default` surfaces non-empty warnings array from sidecar
  const notices = [];
  await handleAgyrsLogoutCommand(["logout", "default"], {
    bridge: {
      async request(cmd) {
        if (cmd === "account_list") {
          return { accounts: [{ id: "default", active: true, isolatedHome: false }] };
        }
        if (cmd === "logout") {
          return { account: "default", warnings: ["CLI logout failed: offline"] };
        }
        return {};
      },
    },
    ctx: { hasUI: false },
    notify: (msg) => notices.push(msg),
    onAuthChanged() {},
  });
  assert.equal(notices.length, 1);
  assert.match(notices[0], /with warning: CLI logout failed: offline/);

  // 2. resolveSidecarBinary rejects a directory path set in AGYRS_OMP_BIN
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "agyrs-omp-dir-bin-"));
  const prevBin = process.env.AGYRS_OMP_BIN;
  try {
    process.env.AGYRS_OMP_BIN = tmpDir;
    assert.throws(() => resolveSidecarBinary(), /AGYRS_OMP_BIN is set to/);
  } finally {
    if (prevBin === undefined) delete process.env.AGYRS_OMP_BIN;
    else process.env.AGYRS_OMP_BIN = prevBin;
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }

  // 3. buildOmpUsageReport returns null when autoFailover is off and the active account failed
  const noActive = buildOmpUsageReport({
    activeAccount: "default",
    autoFailover: false,
    accounts: [
      { id: "default", active: true, disabled: false, error: "not signed in" },
      {
        id: "alice",
        active: false,
        disabled: false,
        usage: [{ modelGroup: "Gemini Models", window: "Five Hour Limit Remaining", remaining: "100%" }],
      },
    ],
  });
  assert.equal(noActive, null);
});
