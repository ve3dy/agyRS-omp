use crate::account_pool::{AccountPool, BackendConnector};
use crate::accounts::probe_account_status;
use crate::acp::client::{AcpBackend, StdioAcpBackend, discover_models};
use crate::config::PluginConfig;
use crate::mcp::server::LoopbackMcpServer;
use crate::models::{DiscoveredModel, ModelsCache, default_fallback_models, to_omp_model_json};
use crate::nano_banana::{ImageGenRequest, ImageGenResponse, run_nano_banana_with_health};
use crate::session_driver::SessionDriver;
#[allow(unused_imports)]
pub use crate::types::{ConfigPatch, OutboundEvent, TurnRequest, TurnStreamEvent};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;
use tokio::sync::{RwLock, mpsc, watch};
use tracing::debug;

pub struct Runtime {
    accounts: AccountPool,
    sessions: SessionDriver,
    models_cache: RwLock<Vec<DiscoveredModel>>,
}

impl Runtime {
    pub async fn new(
        config: PluginConfig,
        outbound_tx: mpsc::UnboundedSender<OutboundEvent>,
    ) -> Result<Arc<Self>> {
        let connector: BackendConnector = Arc::new(|cfg, perm_handler| {
            Box::pin(async move {
                let profile = cfg.guard_profile();
                let backend = StdioAcpBackend::connect(&cfg, profile, Some(perm_handler)).await?;
                Ok(backend as Arc<dyn AcpBackend>)
            })
        });
        Self::with_connector_opts(config, outbound_tx, connector, true, true).await
    }

    #[cfg(test)]
    pub async fn with_connector(
        config: PluginConfig,
        outbound_tx: mpsc::UnboundedSender<OutboundEvent>,
        connector: BackendConnector,
    ) -> Result<Arc<Self>> {
        Self::with_connector_opts(config, outbound_tx, connector, false, false).await
    }

    async fn with_connector_opts(
        config: PluginConfig,
        outbound_tx: mpsc::UnboundedSender<OutboundEvent>,
        connector: BackendConnector,
        persist_config: bool,
        use_cli_oauth_login: bool,
    ) -> Result<Arc<Self>> {
        let tool_timeout_secs = config.tool_call_timeout_secs;
        let accounts = AccountPool::new(
            config,
            outbound_tx.clone(),
            connector,
            persist_config,
            use_cli_oauth_login,
        );
        let mcp_server = Arc::new(LoopbackMcpServer::start(tool_timeout_secs).await?);
        let sessions = SessionDriver::new(mcp_server, outbound_tx);
        let initial_models = ModelsCache::load()
            .map(|c| c.models)
            .filter(|m| !m.is_empty())
            .unwrap_or_else(default_fallback_models);

        Ok(Arc::new(Self {
            accounts,
            sessions,
            models_cache: RwLock::new(initial_models),
        }))
    }

    #[cfg(test)]
    async fn mutate_config<T, F>(&self, mutate: F) -> Result<T>
    where
        F: FnOnce(&mut PluginConfig) -> Result<T>,
    {
        self.accounts.mutate_config(mutate).await
    }

    #[cfg(test)]
    pub(crate) fn set_idle_stall_timeout_for_test(&self, timeout: Option<Duration>) {
        self.sessions.set_idle_stall_timeout_for_test(timeout);
    }

    pub async fn config_snapshot(&self) -> PluginConfig {
        self.accounts.snapshot_config().await
    }

    pub async fn update_config(&self, patch: ConfigPatch) -> Result<PluginConfig> {
        self.accounts.update_config(patch, &self.sessions).await
    }

    pub async fn get_omp_models(&self) -> Vec<Value> {
        self.models_cache
            .read()
            .await
            .iter()
            .map(to_omp_model_json)
            .collect()
    }

    pub async fn reply_permission(&self, permission_id: &str, allowed: bool) {
        self.accounts.reply_permission(permission_id, allowed).await;
    }

    async fn discover_and_store_models(
        &self,
        account_id: &str,
        backend: &dyn AcpBackend,
        cwd: &Path,
    ) -> Result<ModelsCache> {
        let cache = discover_models(backend, cwd).await?;
        if !cache.models.is_empty() {
            let _ = cache.save();
            *self.models_cache.write().await = cache.models.clone();
        }
        if let Some(tier) = &cache.tier_name {
            self.accounts
                .persist_account_tier_if_changed(account_id, tier.clone())
                .await;
        }
        Ok(cache)
    }

    /// Pre-connect the ACP process AND boot its Go language server + OAuth + model catalog
    /// in the background so the user's first prompt skips the ~1s cold start completely.
    pub async fn warmup(&self, cwd: &Path) -> Result<()> {
        let conn = self.accounts.ensure_acp_with_account(&self.sessions).await?;
        if self.accounts.try_claim_warmup()
            && let Err(err) = self
                .discover_and_store_models(&conn.account_id, conn.backend.as_ref(), cwd)
                .await
        {
            self.accounts.mark_warmed(false);
            debug!("background ACP warmup probe failed: {err:#}");
        }
        Ok(())
    }

    #[cfg(test)]
    pub async fn ensure_acp_with_account(&self) -> Result<(String, Arc<dyn AcpBackend>)> {
        let conn = self.accounts.ensure_acp_with_account(&self.sessions).await?;
        Ok((conn.account_id, conn.backend))
    }

    async fn refresh_models_with_backend(
        &self,
        cwd: &Path,
    ) -> Result<(Arc<dyn AcpBackend>, ModelsCache)> {
        let conn = self.accounts.ensure_acp_with_account(&self.sessions).await?;
        let cache = self
            .discover_and_store_models(&conn.account_id, conn.backend.as_ref(), cwd)
            .await?;
        Ok((conn.backend, cache))
    }

    pub async fn refresh_models(&self, cwd: &Path) -> Result<ModelsCache> {
        let (_, cache) = self.refresh_models_with_backend(cwd).await?;
        Ok(cache)
    }

    pub async fn doctor_report(&self, cwd: &Path) -> Result<Value> {
        let acp_res = self.refresh_models_with_backend(cwd).await;

        {
            let cfg_snap = self.accounts.snapshot_config().await;
            let agy_bin_opt = cfg_snap.resolve_agy_bin().ok();
            let active_acct = cfg_snap.active_account_profile();
            if let Some(bin) = agy_bin_opt
                && let Ok(probe) = probe_account_status(&bin, &active_acct).await
            {
                if probe.signed_in {
                    self.accounts
                        .health_mutex()
                        .lock()
                        .await
                        .clear_if_auth_failure(&active_acct.id);
                }
                self.accounts
                    .sync_probe_metadata(&active_acct.id, &probe)
                    .await;
            }
        }

        let cfg = self.config_snapshot().await;
        let agy_bin = cfg
            .resolve_agy_bin()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "not-found".to_string());
        let active_sessions = self.active_session_count().await;

        match acp_res {
            Ok((backend, cache)) => Ok(build_doctor_report_json(
                &agy_bin,
                backend.init_info(),
                &cache,
                &cfg,
                active_sessions,
            )),
            Err(err) => {
                let mut map = build_doctor_base_json(false, &agy_bin, &cfg, active_sessions);
                map.insert("error".to_string(), json!(format!("{err:#}")));
                map.insert("config".to_string(), json!(&cfg));
                Ok(Value::Object(map))
            }
        }
    }

    pub async fn list_accounts(&self, probe_auth: bool, probe_usage: bool) -> Result<Value> {
        self.accounts.list_accounts(probe_auth, probe_usage).await
    }

    pub async fn add_account(
        &self,
        raw_id: Option<&str>,
        login_method: Option<&str>,
    ) -> Result<Value> {
        self.accounts
            .add_account(raw_id, login_method, &self.sessions)
            .await
    }

    pub async fn switch_account(&self, raw_id: &str) -> Result<Value> {
        self.accounts.switch_account(raw_id, &self.sessions).await
    }

    pub async fn remove_account(&self, raw_id: &str) -> Result<Value> {
        self.accounts.remove_account(raw_id, &self.sessions).await
    }

    pub async fn set_account_enabled(&self, raw_id: &str, enabled: bool) -> Result<Value> {
        self.accounts
            .set_account_enabled(raw_id, enabled, &self.sessions)
            .await
    }

    pub async fn set_failover_config(
        &self,
        enabled: Option<bool>,
        cooldown_secs: Option<u64>,
    ) -> Result<Value> {
        self.accounts
            .set_failover_config(enabled, cooldown_secs)
            .await
    }

    pub async fn login_account(&self, raw_id: Option<&str>, method: &str) -> Result<Value> {
        self.accounts
            .login_account(raw_id, method, &self.sessions)
            .await
    }

    pub async fn logout_account(&self, raw_id: Option<&str>) -> Result<Value> {
        self.accounts.logout_account(raw_id, &self.sessions).await
    }

    pub async fn probe_usage(&self, raw_id: Option<&str>) -> Result<Value> {
        self.accounts.probe_usage(raw_id).await
    }

    /// Generate an image using Nano Banana while sharing the live `AccountHealthTracker`
    /// with chat turns so rate-limited/exhausted accounts are skipped across both paths.
    pub async fn generate_image(
        &self,
        req: &ImageGenRequest,
        cancel_rx: Option<watch::Receiver<bool>>,
    ) -> Result<ImageGenResponse> {
        self.accounts.reload_config_from_disk_if_changed().await;
        let cfg = self.accounts.snapshot_config().await;
        run_nano_banana_with_health(&cfg, req, cancel_rx, Some(self.accounts.health_mutex())).await
    }

    /// Synchronously register a turn's cancellation channel BEFORE spawning `run_turn` so an
    /// early `cancel_turn` IPC command can never race ahead and be lost.
    pub async fn register_turn(&self, turn_id: &str) -> watch::Receiver<bool> {
        self.sessions.register_turn(turn_id).await
    }

    pub async fn unregister_turn(&self, turn_id: &str) {
        self.sessions.unregister_turn(turn_id).await;
    }

    pub async fn cancel_turn(&self, turn_id: &str) {
        self.sessions.cancel_turn(turn_id).await;
    }

    pub async fn close_session(&self, omp_session_id: &str) {
        self.sessions
            .close_session(omp_session_id, &self.accounts)
            .await;
    }

    pub async fn shutdown(&self) {
        self.sessions.clear_delta_cache().await;
        self.accounts.reset_acp_backend(&self.sessions).await;
    }

    pub async fn active_session_count(&self) -> usize {
        self.sessions.active_session_count().await
    }

    pub async fn run_turn(
        self: Arc<Self>,
        req: TurnRequest,
        cancel_rx: watch::Receiver<bool>,
    ) {
        self.sessions
            .run_turn(&self.accounts, &self.models_cache, req, cancel_rx)
            .await;
    }
}

fn build_doctor_base_json(
    ok: bool,
    agy_bin: &str,
    cfg: &PluginConfig,
    active_sessions: usize,
) -> serde_json::Map<String, Value> {
    let active_acct = cfg.active_account_profile();
    let Value::Object(map) = json!({
        "ok": ok,
        "agyBin": agy_bin,
        "activeAccount": active_acct.id,
        "activeAccountEmail": active_acct.email,
        "accountCount": cfg.accounts.len(),
        "enabledAccountCount": cfg.enabled_account_count(),
        "autoFailover": cfg.auto_failover,
        "failoverCooldownSecs": cfg.failover_cooldown_secs,
        "toolMode": cfg.tool_mode,
        "permissionMode": cfg.permission_mode,
        "dangerouslySkipPermissions": cfg.should_skip_agy_permissions(cfg.guard_profile()),
        "isolateGeminiDir": cfg.isolate_gemini_dir,
        "includeDefaultCustomizations": cfg.include_default_customizations,
        "batchCoalesceMs": cfg.batch_coalesce_ms,
        "idleStallTimeoutSecs": cfg.idle_stall_timeout_secs,
        "activeSessions": active_sessions,
    }) else {
        unreachable!("json! object literal is always Value::Object");
    };
    map
}

/// Shared doctor JSON schema used by BOTH CLI `agyrs-omp doctor` and IPC `doctor`.
pub fn build_doctor_report_json(
    agy_bin: &str,
    init: &crate::acp::protocol::InitializeResult,
    cache: &ModelsCache,
    cfg: &PluginConfig,
    active_sessions: usize,
) -> Value {
    let mut map = build_doctor_base_json(true, agy_bin, cfg, active_sessions);
    map.insert("protocolVersion".to_string(), json!(init.protocol_version));
    map.insert("agentInfo".to_string(), json!(init.agent_info));
    map.insert("authMethods".to_string(), json!(init.auth_methods));
    map.insert("tierName".to_string(), json!(cache.tier_name));
    map.insert("modelCount".to_string(), json!(cache.models.len()));
    map.insert("models".to_string(), json!(cache.models));
    map.insert(
        "nanoBanana".to_string(),
        json!({
            "available": true,
            "via": "invoke_subagent(image-generator)",
            "dispatcherModel": cfg.image_model
        }),
    );
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::client::{BoxFuture, PromptStream};
    use crate::acp::protocol::{
        AcpToolCallInfo, AcpUsage, AgentInfo, ConfigOption, InitializeResult, McpHttpServer,
        PromptResult, SessionNewResult, SessionUpdateEvent,
    };
    use crate::mcp::bridge::OmpToolDef;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::{Mutex, oneshot};

    struct FakeBackend {
        init: InitializeResult,
        alive: AtomicBool,
        session_counter: AtomicUsize,
        prompts_received: Mutex<Vec<(String, Vec<Value>)>>,
        mcp_urls: Mutex<Vec<McpHttpServer>>,
        scripted_tool_turn: bool,
    }

    impl FakeBackend {
        fn new(scripted_tool_turn: bool) -> Arc<Self> {
            Arc::new(Self {
                init: InitializeResult {
                    protocol_version: 1,
                    agent_capabilities: json!({}),
                    agent_info: Some(AgentInfo {
                        name: "Fake ACP".into(),
                        version: "1.0.0".into(),
                    }),
                    auth_methods: vec![],
                },
                alive: AtomicBool::new(true),
                session_counter: AtomicUsize::new(0),
                prompts_received: Mutex::new(Vec::new()),
                mcp_urls: Mutex::new(Vec::new()),
                scripted_tool_turn,
            })
        }
    }

    impl AcpBackend for FakeBackend {
        fn init_info(&self) -> &InitializeResult {
            &self.init
        }

        fn is_alive(&self) -> BoxFuture<'_, bool> {
            Box::pin(async move { self.alive.load(Ordering::SeqCst) })
        }

        fn shutdown(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.alive.store(false, Ordering::SeqCst);
            })
        }

        fn session_new<'a>(
            &'a self,
            _cwd: &'a Path,
            mcp_servers: Vec<McpHttpServer>,
            _system_prompt_append: Option<&'a str>,
        ) -> BoxFuture<'a, Result<SessionNewResult>> {
            Box::pin(async move {
                let n = self.session_counter.fetch_add(1, Ordering::SeqCst) + 1;
                *self.mcp_urls.lock().await = mcp_servers;
                Ok(SessionNewResult {
                    session_id: format!("fake_sid_{n}"),
                    models: None,
                    modes: None,
                    config_options: vec![],
                    meta: None,
                })
            })
        }

        fn session_set_config_option<'a>(
            &'a self,
            _session_id: &'a str,
            _config_id: &'a str,
            _value: &'a str,
        ) -> BoxFuture<'a, Result<Vec<ConfigOption>>> {
            Box::pin(async move { Ok(vec![]) })
        }

        fn start_prompt(&self, session_id: String, prompt_blocks: Vec<Value>) -> PromptStream {
            let (updates_tx, updates_rx) = mpsc::unbounded_channel();
            let (done_tx, done_rx) = oneshot::channel();
            let scripted = self.scripted_tool_turn;
            let mcp_servers_fut = self.mcp_urls.try_lock().ok().map(|g| g.clone()).unwrap_or_default();

            if let Ok(mut guard) = self.prompts_received.try_lock() {
                guard.push((session_id.clone(), prompt_blocks));
            }

            let worker = tokio::spawn(async move {
                if scripted && !mcp_servers_fut.is_empty() {
                    let srv = &mcp_servers_fut[0];
                    let auth = srv.headers[0].value.clone();
                    // Step 1: emit usage_update then call bridged MCP tool `read`
                    let step1 = AcpUsage {
                        input_tokens: 1000,
                        output_tokens: 50,
                        cached_read_tokens: 0,
                        cached_write_tokens: 0,
                        thought_tokens: 20,
                        total_tokens: 1050,
                    };
                    let _ = updates_tx.send(SessionUpdateEvent::UsageUpdate {
                        session_id: session_id.clone(),
                        turn_usage: Some(step1),
                    });

                    let client = reqwest::Client::new();
                    let resp: Value = client
                        .post(&srv.url)
                        .header("Authorization", auth)
                        .json(&json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "tools/call",
                            "params": { "name": "read", "arguments": { "path": "Cargo.toml" } }
                        }))
                        .send()
                        .await
                        .unwrap()
                        .json()
                        .await
                        .unwrap();

                    let tool_txt = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
                    let _ = updates_tx.send(SessionUpdateEvent::AgentMessageChunk {
                        session_id: session_id.clone(),
                        text: format!("Read result: {tool_txt}"),
                    });

                    // Step 2 cumulative usage
                    let step2_cum = AcpUsage {
                        input_tokens: 1200,
                        output_tokens: 90,
                        cached_read_tokens: 900,
                        cached_write_tokens: 0,
                        thought_tokens: 30,
                        total_tokens: 2190,
                    };
                    let _ = updates_tx.send(SessionUpdateEvent::UsageUpdate {
                        session_id: session_id.clone(),
                        turn_usage: Some(step2_cum.clone()),
                    });
                    let _ = done_tx.send(Ok(PromptResult {
                        stop_reason: "end_turn".into(),
                        usage: Some(step2_cum),
                        meta: None,
                    }));
                } else {
                    let _ = updates_tx.send(SessionUpdateEvent::AgentMessageChunk {
                        session_id: session_id.clone(),
                        text: "hello from fake".into(),
                    });
                    let _ = done_tx.send(Ok(PromptResult {
                        stop_reason: "end_turn".into(),
                        usage: Some(AcpUsage {
                            input_tokens: 100,
                            output_tokens: 10,
                            cached_read_tokens: 0,
                            cached_write_tokens: 0,
                            thought_tokens: 4,
                            total_tokens: 110,
                        }),
                        meta: None,
                    }));
                }
            });

            PromptStream::from_channels(updates_rx, done_rx, Some(worker))
        }

        fn session_cancel(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }

        fn session_close<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move { Ok(()) })
        }

        fn authenticate<'a>(&'a self, _method_id: &'a str) -> BoxFuture<'a, Result<Value>> {
            Box::pin(async move { Ok(json!({})) })
        }

        fn logout(&self) -> BoxFuture<'_, Result<Value>> {
            Box::pin(async move { Ok(json!({})) })
        }
    }

    #[tokio::test]
    async fn bridged_tool_roundtrip_emits_exact_non_overlapping_usage_deltas() {
        let fake = FakeBackend::new(true);
        let fake_for_conn = Arc::clone(&fake);
        let connector: BackendConnector = Arc::new(move |_, _| {
            let b = Arc::clone(&fake_for_conn);
            Box::pin(async move { Ok(b as Arc<dyn AcpBackend>) })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let cfg = PluginConfig {
            batch_coalesce_ms: 10,
            ..Default::default()
        };
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let tools = vec![OmpToolDef {
            name: "read".into(),
            description: "Read file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }];

        // Turn 1: triggers bridged MCP `read` call
        let cancel1 = rt.register_turn("t1").await;
        let req1 = TurnRequest {
            turn_id: "t1".into(),
            session_id: "sess_a".into(),
            model_id: "gemini-4-neon".into(),
            reasoning: Some("low".into()),
            disable_reasoning: false,
            cwd: Some("/tmp".into()),
            system_prompt: Some(json!("Sys")),
            use_cached_system_prompt: false,
            tools: Some(tools.clone()),
            use_cached_tools: false,
            tool_choice: None,
            ephemeral: false,
            messages: vec![json!({"role": "user", "content": [{"type": "text", "text": "read cargo"}]})],
        };
        Arc::clone(&rt).run_turn(req1.clone(), cancel1).await;

        let mut tc_id = String::new();
        let mut turn1_usage = AcpUsage::default();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent { payload } = ev {
                match payload {
                    TurnStreamEvent::ToolCall { id, name, .. } => {
                        assert_eq!(name, "read");
                        tc_id = id;
                    }
                    TurnStreamEvent::Done { stop_reason, usage, .. } => {
                        assert_eq!(stop_reason, "toolUse");
                        turn1_usage = usage;
                    }
                    _ => {}
                }
            }
        }
        assert!(!tc_id.is_empty());
        assert_eq!(turn1_usage.input_tokens, 1000);
        assert_eq!(turn1_usage.output_tokens, 50);
        assert_eq!(turn1_usage.total_tokens, 1050);

        // Turn 2: return toolResult (also exercising cached tools/systemPrompt)
        let cancel2 = rt.register_turn("t2").await;
        let req2 = TurnRequest {
            turn_id: "t2".into(),
            session_id: "sess_a".into(),
            model_id: "gemini-4-neon".into(),
            reasoning: Some("low".into()),
            disable_reasoning: false,
            cwd: Some("/tmp".into()),
            system_prompt: None,
            use_cached_system_prompt: true,
            tools: None,
            use_cached_tools: true,
            tool_choice: None,
            ephemeral: false,
            messages: vec![
                req1.messages[0].clone(),
                json!({"role": "assistant", "content": [{"type": "toolCall", "id": tc_id, "name": "read", "arguments": {"path": "Cargo.toml"}}]}),
                json!({"role": "toolResult", "toolCallId": tc_id, "toolName": "read", "content": [{"type": "text", "text": "agyrs-omp"}]}),
            ],
        };
        Arc::clone(&rt).run_turn(req2, cancel2).await;

        let mut final_text = String::new();
        let mut turn2_usage = AcpUsage::default();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent { payload } = ev {
                match payload {
                    TurnStreamEvent::TextDelta { delta, .. } => final_text.push_str(&delta),
                    TurnStreamEvent::Done { stop_reason, usage, .. } => {
                        assert_eq!(stop_reason, "stop");
                        turn2_usage = usage;
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(final_text, "Read result: agyrs-omp");
        // Delta for turn 2 MUST be exact (1200-1000=200 input, 900 cacheRead, 90-50=40 output, 1140 total)
        assert_eq!(turn2_usage.input_tokens, 200);
        assert_eq!(turn2_usage.cached_read_tokens, 900);
        assert_eq!(turn2_usage.output_tokens, 40);
        assert_eq!(turn2_usage.total_tokens, 1140);
        assert_eq!(turn1_usage.total_tokens + turn2_usage.total_tokens, 2190);
    }

    #[tokio::test]
    async fn early_cancel_before_run_turn_is_never_lost() {
        let fake = FakeBackend::new(false);
        let fake_for_conn = Arc::clone(&fake);
        let connector: BackendConnector = Arc::new(move |_, _| {
            let b = Arc::clone(&fake_for_conn);
            Box::pin(async move { Ok(b as Arc<dyn AcpBackend>) })
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();

        let cancel_rx = rt.register_turn("t_cancel").await;
        rt.cancel_turn("t_cancel").await;

        let req = TurnRequest {
            turn_id: "t_cancel".into(),
            session_id: "s1".into(),
            model_id: "gemini-4-neon".into(),
            reasoning: None,
            disable_reasoning: false,
            cwd: Some("/tmp".into()),
            system_prompt: None,
            use_cached_system_prompt: false,
            tools: Some(vec![]),
            use_cached_tools: false,
            tool_choice: None,
            ephemeral: true,
            messages: vec![json!({"role": "user", "content": "hi"})],
        };
        Arc::clone(&rt).run_turn(req, cancel_rx).await;

        let ev = rx.recv().await.unwrap();
        match ev {
            OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::Error { aborted, .. },
            } => assert!(aborted),
            other => panic!("expected aborted error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn reconnect_clears_stale_sessions_and_multi_turn_never_echoes_assistant() {
        let fake1 = FakeBackend::new(false);
        let fake2 = FakeBackend::new(false);
        let call_n = Arc::new(AtomicUsize::new(0));
        let f1 = Arc::clone(&fake1);
        let f2 = Arc::clone(&fake2);
        let cn = Arc::clone(&call_n);
        let connector: BackendConnector = Arc::new(move |_, _| {
            let idx = cn.fetch_add(1, Ordering::SeqCst);
            let b = if idx == 0 { Arc::clone(&f1) } else { Arc::clone(&f2) };
            Box::pin(async move { Ok(b as Arc<dyn AcpBackend>) })
        });

        let (tx, _rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();

        // Turn 1 on fake1
        let c1 = rt.register_turn("m1").await;
        let u1 = json!({"role": "user", "content": [{"type": "text", "text": "first"}]});
        Arc::clone(&rt)
            .run_turn(
                TurnRequest {
                    turn_id: "m1".into(),
                    session_id: "s_multi".into(),
                    model_id: "gemini-4-neon".into(),
                    reasoning: None,
                    disable_reasoning: false,
                    cwd: Some("/tmp".into()),
                    system_prompt: None,
                    use_cached_system_prompt: false,
                    tools: Some(vec![]),
                    use_cached_tools: false,
                    tool_choice: None,
                    ephemeral: false,
                    messages: vec![u1.clone()],
                },
                c1,
            )
            .await;

        // Turn 2 on SAME alive fake1: assistant reply must NOT be echoed back
        let c2 = rt.register_turn("m2").await;
        let a1 = json!({"role": "assistant", "content": [{"type": "text", "text": "SECRET_ASSISTANT_REPLY"}]});
        let u2 = json!({"role": "user", "content": [{"type": "text", "text": "second"}]});
        Arc::clone(&rt)
            .run_turn(
                TurnRequest {
                    turn_id: "m2".into(),
                    session_id: "s_multi".into(),
                    model_id: "gemini-4-neon".into(),
                    reasoning: None,
                    disable_reasoning: false,
                    cwd: Some("/tmp".into()),
                    system_prompt: None,
                    use_cached_system_prompt: false,
                    tools: Some(vec![]),
                    use_cached_tools: false,
                    tool_choice: None,
                    ephemeral: false,
                    messages: vec![u1.clone(), a1.clone(), u2.clone()],
                },
                c2,
            )
            .await;

        {
            let prompts = fake1.prompts_received.lock().await;
            assert_eq!(prompts.len(), 2);
            let serialized_p2 = serde_json::to_string(&prompts[1].1).unwrap();
            assert!(serialized_p2.contains("second"));
            assert!(!serialized_p2.contains("SECRET_ASSISTANT_REPLY"));
        }

        // Simulate fake1 crash -> Turn 3 must reconnect to fake2 and create a fresh session
        fake1.alive.store(false, Ordering::SeqCst);
        let c3 = rt.register_turn("m3").await;
        Arc::clone(&rt)
            .run_turn(
                TurnRequest {
                    turn_id: "m3".into(),
                    session_id: "s_multi".into(),
                    model_id: "gemini-4-neon".into(),
                    reasoning: None,
                    disable_reasoning: false,
                    cwd: Some("/tmp".into()),
                    system_prompt: None,
                    use_cached_system_prompt: false,
                    tools: Some(vec![]),
                    use_cached_tools: false,
                    tool_choice: None,
                    ephemeral: false,
                    messages: vec![
                        u1,
                        a1,
                        u2,
                        json!({"role": "assistant", "content": [{"type": "text", "text": "ans2"}]}),
                        json!({"role": "user", "content": [{"type": "text", "text": "third"}]}),
                    ],
                },
                c3,
            )
            .await;

        assert_eq!(fake2.session_counter.load(Ordering::SeqCst), 1);
    }

    /// Scriptable backend for deterministic multi-account switching & auto-failover tests.
    enum ScriptedBehavior {
        OkReply(String),
        OkChunksWithUsage {
            chunks: Vec<String>,
            usage: Option<AcpUsage>,
        },
        SessionNewError(String),
        PromptError(String),
        MidStreamError { partial: String, error: String },
        AuthError(String),
        LogoutError(String),
        FailOnceThenOk {
            failed: AtomicBool,
            error: String,
            reply: String,
        },
    }

    struct ScriptedAccountBackend {
        init: InitializeResult,
        alive: AtomicBool,
        behavior: ScriptedBehavior,
        prompts_received: Mutex<Vec<Vec<Value>>>,
    }

    impl ScriptedAccountBackend {
        fn new(behavior: ScriptedBehavior) -> Arc<Self> {
            Arc::new(Self {
                init: InitializeResult {
                    protocol_version: 1,
                    agent_capabilities: json!({}),
                    agent_info: Some(AgentInfo {
                        name: "Scripted ACP".into(),
                        version: "1.0.0".into(),
                    }),
                    auth_methods: vec![],
                },
                alive: AtomicBool::new(true),
                behavior,
                prompts_received: Mutex::new(Vec::new()),
            })
        }
    }

    impl AcpBackend for ScriptedAccountBackend {
        fn init_info(&self) -> &InitializeResult {
            &self.init
        }
        fn is_alive(&self) -> BoxFuture<'_, bool> {
            Box::pin(async move { self.alive.load(Ordering::SeqCst) })
        }
        fn shutdown(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.alive.store(false, Ordering::SeqCst);
            })
        }
        fn session_new<'a>(
            &'a self,
            _cwd: &'a Path,
            _mcp_servers: Vec<McpHttpServer>,
            _system_prompt_append: Option<&'a str>,
        ) -> BoxFuture<'a, Result<SessionNewResult>> {
            let err = match &self.behavior {
                ScriptedBehavior::SessionNewError(e) => Some(e.clone()),
                _ => None,
            };
            Box::pin(async move {
                if let Some(msg) = err {
                    anyhow::bail!("{msg}");
                }
                Ok(SessionNewResult {
                    session_id: "scripted_sid".into(),
                    models: None,
                    modes: None,
                    config_options: vec![],
                    meta: None,
                })
            })
        }
        fn session_set_config_option<'a>(
            &'a self,
            _session_id: &'a str,
            _config_id: &'a str,
            _value: &'a str,
        ) -> BoxFuture<'a, Result<Vec<ConfigOption>>> {
            Box::pin(async move { Ok(vec![]) })
        }
        fn start_prompt(&self, session_id: String, prompt_blocks: Vec<Value>) -> PromptStream {
            if let Ok(mut g) = self.prompts_received.try_lock() {
                g.push(prompt_blocks);
            }
            let (updates_tx, updates_rx) = mpsc::unbounded_channel();
            let (done_tx, done_rx) = oneshot::channel();
            match &self.behavior {
                ScriptedBehavior::OkReply(reply) => {
                    let reply = reply.clone();
                    let worker = tokio::spawn(async move {
                        let _ = updates_tx.send(SessionUpdateEvent::AgentMessageChunk {
                            session_id,
                            text: reply,
                        });
                        let _ = done_tx.send(Ok(PromptResult {
                            stop_reason: "end_turn".into(),
                            usage: None,
                            meta: None,
                        }));
                    });
                    PromptStream::from_channels(updates_rx, done_rx, Some(worker))
                }
                ScriptedBehavior::OkChunksWithUsage { chunks, usage } => {
                    let chunks = chunks.clone();
                    let usage = usage.clone();
                    let worker = tokio::spawn(async move {
                        for chunk in chunks {
                            let _ = updates_tx.send(SessionUpdateEvent::AgentMessageChunk {
                                session_id: session_id.clone(),
                                text: chunk,
                            });
                        }
                        let _ = done_tx.send(Ok(PromptResult {
                            stop_reason: "end_turn".into(),
                            usage,
                            meta: None,
                        }));
                    });
                    PromptStream::from_channels(updates_rx, done_rx, Some(worker))
                }
                ScriptedBehavior::PromptError(err) => {
                    let err = err.clone();
                    let worker = tokio::spawn(async move {
                        let _ = done_tx.send(Err(err));
                    });
                    PromptStream::from_channels(updates_rx, done_rx, Some(worker))
                }
                ScriptedBehavior::MidStreamError { partial, error } => {
                    let partial = partial.clone();
                    let error = error.clone();
                    let worker = tokio::spawn(async move {
                        let _ = updates_tx.send(SessionUpdateEvent::AgentMessageChunk {
                            session_id,
                            text: partial,
                        });
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        let _ = done_tx.send(Err(error));
                    });
                    PromptStream::from_channels(updates_rx, done_rx, Some(worker))
                }
                ScriptedBehavior::SessionNewError(err)
                | ScriptedBehavior::AuthError(err)
                | ScriptedBehavior::LogoutError(err) => {
                    let err = err.clone();
                    let worker = tokio::spawn(async move {
                        let _ = done_tx.send(Err(err));
                    });
                    PromptStream::from_channels(updates_rx, done_rx, Some(worker))
                }
                ScriptedBehavior::FailOnceThenOk {
                    failed,
                    error,
                    reply,
                } => {
                    if !failed.swap(true, Ordering::SeqCst) {
                        let err = error.clone();
                        let worker = tokio::spawn(async move {
                            let _ = done_tx.send(Err(err));
                        });
                        PromptStream::from_channels(updates_rx, done_rx, Some(worker))
                    } else {
                        let reply = reply.clone();
                        let worker = tokio::spawn(async move {
                            let _ = updates_tx.send(SessionUpdateEvent::AgentMessageChunk {
                                session_id,
                                text: reply,
                            });
                            let _ = done_tx.send(Ok(PromptResult {
                                stop_reason: "end_turn".into(),
                                usage: None,
                                meta: None,
                            }));
                        });
                        PromptStream::from_channels(updates_rx, done_rx, Some(worker))
                    }
                }
            }
        }
        fn session_cancel(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }
        fn session_close<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move { Ok(()) })
        }
        fn authenticate<'a>(&'a self, _method_id: &'a str) -> BoxFuture<'a, Result<Value>> {
            let err = match &self.behavior {
                ScriptedBehavior::AuthError(e) => Some(e.clone()),
                _ => None,
            };
            Box::pin(async move {
                if let Some(msg) = err {
                    anyhow::bail!("{msg}");
                }
                Ok(json!({}))
            })
        }
        fn logout(&self) -> BoxFuture<'_, Result<Value>> {
            let err = match &self.behavior {
                ScriptedBehavior::LogoutError(e) => Some(e.clone()),
                _ => None,
            };
            Box::pin(async move {
                if let Some(msg) = err {
                    anyhow::bail!("{msg}");
                }
                Ok(json!({}))
            })
        }
    }

    fn simple_turn_req(turn_id: &str, session_id: &str, text: &str) -> TurnRequest {
        TurnRequest {
            turn_id: turn_id.into(),
            session_id: session_id.into(),
            model_id: "gemini-4-neon".into(),
            reasoning: None,
            disable_reasoning: false,
            cwd: Some("/tmp".into()),
            system_prompt: Some(json!("Sys")),
            use_cached_system_prompt: false,
            tools: Some(vec![]),
            use_cached_tools: false,
            tool_choice: None,
            ephemeral: false,
            messages: vec![json!({"role": "user", "content": [{"type": "text", "text": text}]})],
        }
    }

    #[tokio::test]
    async fn auto_failover_switches_account_on_429_and_completes_same_turn() {
        let mut cfg = PluginConfig::default();
        cfg.add_account("work").unwrap();
        let connected = Arc::new(Mutex::new(Vec::<String>::new()));
        let conn_log = Arc::clone(&connected);

        let connector: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            let conn_log = Arc::clone(&conn_log);
            Box::pin(async move {
                conn_log.lock().await.push(acct.clone());
                let backend: Arc<dyn AcpBackend> = if acct == "default" {
                    ScriptedAccountBackend::new(ScriptedBehavior::PromptError(
                        "HTTP 429 RESOURCE_EXHAUSTED: quota exceeded".into(),
                    ))
                } else {
                    ScriptedAccountBackend::new(ScriptedBehavior::OkReply(
                        "answered from work".into(),
                    ))
                };
                Ok(backend)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let c1 = rt.register_turn("f1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("f1", "s_fail", "hello"), c1)
            .await;

        let mut text = String::new();
        let mut saw_switch = false;
        let mut saw_done = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::AccountSwitched {
                    from,
                    to,
                    automatic,
                    ..
                } => {
                    assert_eq!(from, "default");
                    assert_eq!(to, "work");
                    assert!(automatic);
                    saw_switch = true;
                }
                OutboundEvent::TurnEvent { payload } => match payload {
                    TurnStreamEvent::TextDelta { delta, .. } => text.push_str(&delta),
                    TurnStreamEvent::Done { stop_reason, .. } => {
                        assert_eq!(stop_reason, "stop");
                        saw_done = true;
                    }
                    TurnStreamEvent::Error { message, .. } => {
                        panic!("unexpected error after failover: {message}");
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        assert!(saw_switch);
        assert!(saw_done);
        assert_eq!(text, "answered from work");
        assert_eq!(rt.config_snapshot().await.active_account, "work");
        assert_eq!(*connected.lock().await, vec!["default", "work"]);
    }

    #[tokio::test]
    async fn auto_failover_switches_on_inline_agy_quota_message_chunk_and_completes_same_turn() {
        let mut cfg = PluginConfig::default();
        cfg.add_account("work").unwrap();

        let connector: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            Box::pin(async move {
                let backend: Arc<dyn AcpBackend> = if acct == "default" {
                    // Exact wire format emitted by `agy acp` `sendStepUpdatesForGen` + `awaitTurnRelease`
                    // when hitting `Individual quota reached` (agent_message_chunk + end_turn, no RPC error).
                    ScriptedAccountBackend::new(ScriptedBehavior::OkChunksWithUsage {
                        chunks: vec![
                            "\n⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h29m44s.\n"
                                .into(),
                        ],
                        usage: None,
                    })
                } else {
                    ScriptedAccountBackend::new(ScriptedBehavior::OkReply(
                        "answered cleanly from work".into(),
                    ))
                };
                Ok(backend)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let c1 = rt.register_turn("iq1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("iq1", "s_iq", "skip gofile"), c1)
            .await;

        let mut text = String::new();
        let mut saw_switch = false;
        let mut switch_cooldown = None;
        let mut saw_done = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::AccountSwitched {
                    from,
                    to,
                    automatic,
                    cooldown_secs,
                    ..
                } => {
                    assert_eq!(from, "default");
                    assert_eq!(to, "work");
                    assert!(automatic);
                    switch_cooldown = cooldown_secs;
                    saw_switch = true;
                }
                OutboundEvent::TurnEvent { payload } => match payload {
                    TurnStreamEvent::TextDelta { delta, .. } => text.push_str(&delta),
                    TurnStreamEvent::Done { stop_reason, .. } => {
                        assert_eq!(stop_reason, "stop");
                        saw_done = true;
                    }
                    TurnStreamEvent::Error { message, .. } => {
                        panic!("unexpected error after inline failover: {message}");
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        assert!(saw_switch, "expected automatic AccountSwitched event");
        assert_eq!(switch_cooldown, Some(3600));
        assert!(saw_done);
        assert_eq!(
            text, "answered cleanly from work",
            "quota banner must not leak into assistant output before failover"
        );
        assert_eq!(rt.config_snapshot().await.active_account, "work");
    }

    #[tokio::test]
    async fn auto_failover_handles_bare_quota_chunk_without_false_positives_when_model_generates_tokens() {
        // 1. Bare quota banner with zero output tokens triggers transparent failover.
        let mut cfg = PluginConfig::default();
        cfg.add_account("work").unwrap();
        let connector: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            Box::pin(async move {
                let backend: Arc<dyn AcpBackend> = if acct == "default" {
                    ScriptedAccountBackend::new(ScriptedBehavior::OkChunksWithUsage {
                        chunks: vec![
                            "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 15m30s."
                                .into(),
                        ],
                        usage: None,
                    })
                } else {
                    ScriptedAccountBackend::new(ScriptedBehavior::OkReply("from work".into()))
                };
                Ok(backend)
            })
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();
        let c1 = rt.register_turn("bare1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("bare1", "s_bare1", "skip gofile"), c1)
            .await;

        let mut text = String::new();
        let mut cooldown = None;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::AccountSwitched { cooldown_secs, .. } => cooldown = cooldown_secs,
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TextDelta { delta, .. },
                } => text.push_str(&delta),
                _ => {}
            }
        }
        assert_eq!(text, "from work");
        assert_eq!(cooldown, Some(930));
        assert_eq!(rt.config_snapshot().await.active_account, "work");

        // 2. Real model reply with output_tokens > 0 echoing the exact banner text MUST NOT fail over.
        let mut cfg2 = PluginConfig::default();
        cfg2.add_account("work").unwrap();
        let connector2: BackendConnector = Arc::new(move |c, _| {
            assert_eq!(c.active_account, "default");
            Box::pin(async move {
                Ok(ScriptedAccountBackend::new(ScriptedBehavior::OkChunksWithUsage {
                    chunks: vec!["Individual quota reached.".into()],
                    usage: Some(AcpUsage {
                        input_tokens: 10,
                        output_tokens: 4,
                        total_tokens: 14,
                        ..Default::default()
                    }),
                }) as Arc<dyn AcpBackend>)
            })
        });
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let rt2 = Runtime::with_connector(cfg2, tx2, connector2).await.unwrap();
        let c2 = rt2.register_turn("bare2").await;
        Arc::clone(&rt2)
            .run_turn(simple_turn_req("bare2", "s_bare2", "echo that string"), c2)
            .await;

        let mut text2 = String::new();
        let mut switched2 = false;
        while let Ok(ev) = rx2.try_recv() {
            match ev {
                OutboundEvent::AccountSwitched { .. } => switched2 = true,
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TextDelta { delta, .. },
                } => text2.push_str(&delta),
                _ => {}
            }
        }
        assert!(!switched2);
        assert_eq!(text2, "Individual quota reached.");
        assert_eq!(rt2.config_snapshot().await.active_account, "default");
    }

    #[tokio::test]
    async fn mid_stream_inline_quota_warning_arms_next_account_for_subsequent_turns() {
        let mut cfg = PluginConfig::default();
        cfg.add_account("work").unwrap();

        let connector: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            Box::pin(async move {
                let backend: Arc<dyn AcpBackend> = if acct == "default" {
                    ScriptedAccountBackend::new(ScriptedBehavior::OkChunksWithUsage {
                        chunks: vec![
                            "partial output ".into(),
                            "\n⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h29m44s.\n"
                                .into(),
                        ],
                        usage: None,
                    })
                } else {
                    ScriptedAccountBackend::new(ScriptedBehavior::OkReply("from work".into()))
                };
                Ok(backend)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();
        let c1 = rt.register_turn("mid_iq").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("mid_iq", "s_mid_iq", "go"), c1)
            .await;

        let mut text = String::new();
        let mut err_msg = None;
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent { payload } = ev {
                match payload {
                    TurnStreamEvent::TextDelta { delta, .. } => text.push_str(&delta),
                    TurnStreamEvent::Error { message, .. } => err_msg = Some(message),
                    _ => {}
                }
            }
        }
        assert_eq!(text, "partial output ");
        let err = err_msg.expect("should emit terminal error instead of silent done");
        assert!(err.contains("Individual quota reached"));
        assert!(err.contains("work"));
        assert_eq!(rt.config_snapshot().await.active_account, "work");
    }

    #[tokio::test]
    async fn auto_failover_recovers_from_session_new_auth_error_and_skips_disabled() {
        let mut cfg = PluginConfig::default();
        cfg.add_account("disabled_acct").unwrap();
        cfg.set_account_disabled("disabled_acct", true).unwrap();
        cfg.add_account("backup").unwrap();

        let connector: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            Box::pin(async move {
                let backend: Arc<dyn AcpBackend> = match acct.as_str() {
                    "default" => ScriptedAccountBackend::new(ScriptedBehavior::SessionNewError(
                        "ACP RPC error (-32000): Authentication required".into(),
                    )),
                    "backup" => ScriptedAccountBackend::new(ScriptedBehavior::OkReply(
                        "ok from backup".into(),
                    )),
                    other => panic!("disabled or unexpected account connected: {other}"),
                };
                Ok(backend)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let c1 = rt.register_turn("a1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("a1", "s_auth", "ping"), c1)
            .await;

        let mut text = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::TextDelta { delta, .. },
            } = ev
            {
                text.push_str(&delta);
            }
        }
        assert_eq!(text, "ok from backup");
        assert_eq!(rt.config_snapshot().await.active_account, "backup");
    }

    #[tokio::test]
    async fn mid_stream_429_arms_next_account_without_duplicating_partial_output() {
        let mut cfg = PluginConfig::default();
        cfg.add_account("work").unwrap();

        let connector: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            Box::pin(async move {
                let backend: Arc<dyn AcpBackend> = if acct == "default" {
                    ScriptedAccountBackend::new(ScriptedBehavior::MidStreamError {
                        partial: "halfway ".into(),
                        error: "HTTP 429 rate limit".into(),
                    })
                } else {
                    ScriptedAccountBackend::new(ScriptedBehavior::OkReply("fresh from work".into()))
                };
                Ok(backend)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let c1 = rt.register_turn("mid1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("mid1", "s_mid", "go"), c1)
            .await;

        let mut text = String::new();
        let mut err_msg = None;
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent { payload } = ev {
                match payload {
                    TurnStreamEvent::TextDelta { delta, .. } => text.push_str(&delta),
                    TurnStreamEvent::Error { message, .. } => err_msg = Some(message),
                    _ => {}
                }
            }
        }
        // Must NOT duplicate output by replaying into same turn, but MUST arm "work" for next turn.
        assert_eq!(text, "halfway ");
        assert!(err_msg.as_deref().unwrap_or("").contains("work"));
        assert_eq!(rt.config_snapshot().await.active_account, "work");
    }

    #[tokio::test]
    async fn all_accounts_exhausted_reports_combined_error_and_respects_disabled_failover() {
        // Case 1: all enabled accounts hit 429 -> tries each once, returns combined error.
        let mut cfg = PluginConfig::default();
        cfg.add_account("work").unwrap();
        let connector: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            Box::pin(async move {
                Ok(ScriptedAccountBackend::new(ScriptedBehavior::PromptError(
                    format!("429 quota exceeded on {acct}"),
                )) as Arc<dyn AcpBackend>)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();
        let c1 = rt.register_turn("ex1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("ex1", "s_ex", "hi"), c1)
            .await;

        let mut final_err = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::Error { message, .. },
            } = ev
            {
                final_err = message;
            }
        }
        assert!(final_err.contains("All 2 Antigravity accounts failed"));
        assert!(final_err.contains("default"));
        assert!(final_err.contains("work"));

        // Case 2: auto_failover = false -> stops on first account without switching.
        let mut cfg2 = PluginConfig {
            auto_failover: false,
            ..Default::default()
        };
        cfg2.add_account("work").unwrap();
        let connector2: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            Box::pin(async move {
                assert_eq!(acct, "default");
                Ok(ScriptedAccountBackend::new(ScriptedBehavior::PromptError(
                    "429 quota exceeded".into(),
                )) as Arc<dyn AcpBackend>)
            })
        });
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let rt2 = Runtime::with_connector(cfg2, tx2, connector2).await.unwrap();
        let c2 = rt2.register_turn("nof1").await;
        Arc::clone(&rt2)
            .run_turn(simple_turn_req("nof1", "s_nof", "hi"), c2)
            .await;

        let mut switched = false;
        while let Ok(ev) = rx2.try_recv() {
            if matches!(ev, OutboundEvent::AccountSwitched { .. }) {
                switched = true;
            }
        }
        assert!(!switched);
        assert_eq!(rt2.config_snapshot().await.active_account, "default");
    }

    #[tokio::test]
    async fn manual_account_switch_swaps_backend_and_preserves_delta_cache() {
        let mut cfg = PluginConfig::default();
        cfg.add_account("work").unwrap();
        let seen_accounts = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_accounts);

        let connector: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            let seen_clone = Arc::clone(&seen_clone);
            Box::pin(async move {
                seen_clone.lock().await.push(acct.clone());
                Ok(ScriptedAccountBackend::new(ScriptedBehavior::OkReply(
                    format!("from:{acct}"),
                )) as Arc<dyn AcpBackend>)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        // Turn 1 on default populates session delta cache
        let c1 = rt.register_turn("sw1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("sw1", "s_sw", "one"), c1)
            .await;
        while rx.try_recv().is_ok() {}

        // Switch manually to "work"
        let sw_res = rt.switch_account("work").await.unwrap();
        assert_eq!(sw_res["activeAccount"], "work");

        // Turn 2 sends use_cached_tools/use_cached_system_prompt = true after switch
        let c2 = rt.register_turn("sw2").await;
        let mut req2 = simple_turn_req("sw2", "s_sw", "two");
        req2.use_cached_tools = true;
        req2.use_cached_system_prompt = true;
        req2.tools = None;
        req2.system_prompt = None;
        Arc::clone(&rt).run_turn(req2, c2).await;

        let mut reply = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::TextDelta { delta, .. },
            } = ev
            {
                reply.push_str(&delta);
            }
        }
        assert_eq!(reply, "from:work");
        assert_eq!(*seen_accounts.lock().await, vec!["default", "work"]);
    }

    #[tokio::test]
    async fn concurrent_429_turns_converge_single_flight_onto_second_account() {
        let mut cfg = PluginConfig::default();
        cfg.add_account("work").unwrap();
        cfg.add_account("backup").unwrap();

        let connector: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            Box::pin(async move {
                let backend: Arc<dyn AcpBackend> = match acct.as_str() {
                    "default" => ScriptedAccountBackend::new(ScriptedBehavior::PromptError(
                        "HTTP 429 RESOURCE_EXHAUSTED".into(),
                    )),
                    "work" => {
                        ScriptedAccountBackend::new(ScriptedBehavior::OkReply("from:work".into()))
                    }
                    "backup" => ScriptedAccountBackend::new(ScriptedBehavior::OkReply(
                        "from:backup".into(),
                    )),
                    other => panic!("unexpected account {other}"),
                };
                Ok(backend)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let c1 = rt.register_turn("conc1").await;
        let c2 = rt.register_turn("conc2").await;
        let h1 = tokio::spawn(Arc::clone(&rt).run_turn(simple_turn_req("conc1", "sc1", "a"), c1));
        let h2 = tokio::spawn(Arc::clone(&rt).run_turn(simple_turn_req("conc2", "sc2", "b"), c2));
        h1.await.unwrap();
        h2.await.unwrap();

        let mut switches = 0usize;
        let mut replies = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::AccountSwitched { from, to, .. } => {
                    assert_eq!(from, "default");
                    assert_eq!(to, "work");
                    switches += 1;
                }
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TextDelta { delta, .. },
                } => replies.push(delta),
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::Error { message, .. },
                } => panic!("unexpected error: {message}"),
                _ => {}
            }
        }
        // Single-flight: only ONE failover switch event emitted, and active account stays "work" (never double-jumped to "backup").
        assert_eq!(switches, 1);
        assert_eq!(replies, vec!["from:work", "from:work"]);
        assert_eq!(rt.config_snapshot().await.active_account, "work");
    }

    #[tokio::test]
    async fn add_account_rolls_back_active_account_when_login_fails() {
        let cfg = PluginConfig::default();
        let connector: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            Box::pin(async move {
                let backend: Arc<dyn AcpBackend> = match acct.as_str() {
                    "work" => ScriptedAccountBackend::new(ScriptedBehavior::AuthError(
                        "OAuth cancelled by user".into(),
                    )),
                    _ => ScriptedAccountBackend::new(ScriptedBehavior::OkReply("ok".into())),
                };
                Ok(backend)
            })
        });

        let (tx, _rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let err = rt.add_account(Some("work"), Some("oauth-personal")).await;
        assert!(err.is_err());

        let snap = rt.config_snapshot().await;
        // Failed login must roll back BOTH active_account AND remove the empty profile slot.
        assert!(snap.find_account("work").is_none());
        assert_eq!(snap.active_account, "default");
    }

    #[tokio::test]
    async fn failover_active_account_survives_subsequent_mutate_config() {
        let mut cfg = PluginConfig::default();
        cfg.add_account("work").unwrap();
        let connector: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            Box::pin(async move {
                let backend: Arc<dyn AcpBackend> = if acct == "default" {
                    ScriptedAccountBackend::new(ScriptedBehavior::PromptError(
                        "HTTP 429 RESOURCE_EXHAUSTED".into(),
                    ))
                } else {
                    ScriptedAccountBackend::new(ScriptedBehavior::OkReply("from:work".into()))
                };
                Ok(backend)
            })
        });

        let (tx, _rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let c1 = rt.register_turn("fp1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("fp1", "s_fp", "hello"), c1)
            .await;
        assert_eq!(rt.config_snapshot().await.active_account, "work");

        // Subsequent config mutation must keep active_account on "work" (never snap back).
        rt.set_failover_config(Some(true), Some(120)).await.unwrap();
        assert_eq!(rt.config_snapshot().await.active_account, "work");
        assert_eq!(rt.config_snapshot().await.failover_cooldown_secs, 120);
    }

    #[tokio::test]
    async fn unregister_turn_removes_active_turn_entry() {
        let cfg = PluginConfig::default();
        let connector: BackendConnector = Arc::new(|_, _| {
            Box::pin(async move {
                Ok(ScriptedAccountBackend::new(ScriptedBehavior::OkReply("ok".into()))
                    as Arc<dyn AcpBackend>)
            })
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let _rx = rt.register_turn("img-turn-1").await;
        assert!(rt.sessions.has_active_turn("img-turn-1").await);

        rt.unregister_turn("img-turn-1").await;
        assert!(!rt.sessions.has_active_turn("img-turn-1").await);
    }

    #[tokio::test]
    async fn logout_account_does_not_spawn_backend_and_continues_on_rpc_failure() {
        let mut cfg = PluginConfig::default();
        cfg.update_account_metadata(
            "default",
            Some("user@example.com".into()),
            Some("Pro".into()),
        );
        let spawns = Arc::new(AtomicUsize::new(0));
        let spawns_clone = Arc::clone(&spawns);

        let connector: BackendConnector = Arc::new(move |_, _| {
            let spawns_clone = Arc::clone(&spawns_clone);
            Box::pin(async move {
                spawns_clone.fetch_add(1, Ordering::SeqCst);
                Ok(ScriptedAccountBackend::new(ScriptedBehavior::LogoutError(
                    "RPC logout failed".into(),
                )) as Arc<dyn AcpBackend>)
            })
        });

        let (tx, _rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        // 1. When no ACP backend is running, logout_account must NOT spawn one.
        let res1 = rt.logout_account(None).await.unwrap();
        assert_eq!(res1["account"], "default");
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
        let acct1 = rt.config_snapshot().await.active_account_profile();
        assert_eq!(acct1.email, None);
        assert_eq!(acct1.tier_name, None);

        // 2. When a backend IS running and logout() fails, logout_account must still reset ACP
        //    and clear metadata instead of aborting with an error.
        rt.mutate_config(|c| {
            c.update_account_metadata(
                "default",
                Some("user@example.com".into()),
                Some("Pro".into()),
            );
            Ok(())
        })
        .await
        .unwrap();
        let _ = rt.ensure_acp_with_account().await.unwrap();
        assert_eq!(spawns.load(Ordering::SeqCst), 1);

        let res2 = rt.logout_account(None).await.unwrap();
        assert_eq!(res2["account"], "default");
        assert!(res2.get("warnings").and_then(|v| v.as_array()).is_some_and(|w| !w.is_empty()));
        assert!(!rt.accounts.has_active_backend().await);
        let acct2 = rt.config_snapshot().await.active_account_profile();
        assert_eq!(acct2.email, None);
        assert_eq!(acct2.tier_name, None);
    }

    #[tokio::test]
    async fn failed_turn_does_not_commit_sync_so_retry_resends_user_message() {
        let cfg = PluginConfig {
            auto_failover: false,
            ..Default::default()
        };
        let backend = ScriptedAccountBackend::new(ScriptedBehavior::FailOnceThenOk {
            failed: AtomicBool::new(false),
            error: "transient server error".into(),
            reply: "recovered".into(),
        });
        let backend_ref = Arc::clone(&backend);

        let connector: BackendConnector = Arc::new(move |_, _| {
            let b = Arc::clone(&backend_ref);
            Box::pin(async move { Ok(b as Arc<dyn AcpBackend>) })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        // Turn 1 fails.
        let c1 = rt.register_turn("sync1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("sync1", "s_sync", "important question"), c1)
            .await;
        while rx.try_recv().is_ok() {}

        // Turn 2 retries with the same messages on the same session.
        let c2 = rt.register_turn("sync2").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("sync2", "s_sync", "important question"), c2)
            .await;

        let mut reply = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::TextDelta { delta, .. },
            } = ev
            {
                reply.push_str(&delta);
            }
        }
        assert_eq!(reply, "recovered");

        let prompts = backend.prompts_received.lock().await;
        assert_eq!(prompts.len(), 2);
        let second_prompt_json = serde_json::to_string(&prompts[1]).unwrap();
        assert!(
            second_prompt_json.contains("important question"),
            "retry must re-send original user message instead of 'Continue.': {second_prompt_json}"
        );
        assert!(
            !second_prompt_json.contains("Continue."),
            "retry must not fall back to 'Continue.': {second_prompt_json}"
        );
    }

    struct OfflineModelRecoveryBackend {
        alive: AtomicBool,
        online: AtomicBool,
        fail_set_config_when_offline: bool,
        set_config_calls: Mutex<Vec<(String, String)>>,
    }

    impl OfflineModelRecoveryBackend {
        fn new(fail_set_config_when_offline: bool) -> Arc<Self> {
            Arc::new(Self {
                alive: AtomicBool::new(true),
                online: AtomicBool::new(false),
                fail_set_config_when_offline,
                set_config_calls: Mutex::new(Vec::new()),
            })
        }
    }

    impl AcpBackend for OfflineModelRecoveryBackend {
        fn init_info(&self) -> &InitializeResult {
            static INIT: std::sync::LazyLock<InitializeResult> =
                std::sync::LazyLock::new(|| InitializeResult {
                    protocol_version: 1,
                    agent_info: None,
                    auth_methods: vec![],
                    agent_capabilities: Value::Null,
                });
            &INIT
        }

        fn is_alive(&self) -> BoxFuture<'_, bool> {
            Box::pin(async move { self.alive.load(Ordering::SeqCst) })
        }

        fn shutdown(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.alive.store(false, Ordering::SeqCst);
            })
        }

        fn session_new<'a>(
            &'a self,
            _cwd: &'a Path,
            _mcp_servers: Vec<McpHttpServer>,
            _system_prompt_append: Option<&'a str>,
        ) -> BoxFuture<'a, Result<SessionNewResult>> {
            Box::pin(async move {
                Ok(SessionNewResult {
                    session_id: "offline_sid".into(),
                    models: None,
                    modes: None,
                    config_options: vec![],
                    meta: None,
                })
            })
        }

        fn session_set_config_option<'a>(
            &'a self,
            _session_id: &'a str,
            config_id: &'a str,
            value: &'a str,
        ) -> BoxFuture<'a, Result<Vec<ConfigOption>>> {
            let cid = config_id.to_string();
            let val = value.to_string();
            Box::pin(async move {
                self.set_config_calls.lock().await.push((cid.clone(), val.clone()));
                if !self.online.load(Ordering::SeqCst) {
                    if self.fail_set_config_when_offline && cid == "model" {
                        anyhow::bail!("dial tcp 172.217.114.4:443: i/o timeout");
                    }
                    return Ok(vec![]);
                }
                Ok(vec![
                    ConfigOption {
                        id: "model".into(),
                        name: "Model".into(),
                        category: Some("model".into()),
                        kind: Some("select".into()),
                        current_value: Some("gemini-4-neon".into()),
                        options: vec![],
                    },
                    ConfigOption {
                        id: "thought_level".into(),
                        name: "Thought Level".into(),
                        category: None,
                        kind: Some("select".into()),
                        current_value: Some("high".into()),
                        options: vec![],
                    },
                ])
            })
        }

        fn start_prompt(&self, _session_id: String, _prompt_blocks: Vec<Value>) -> PromptStream {
            let (updates_tx, updates_rx) = mpsc::unbounded_channel();
            let (done_tx, done_rx) = oneshot::channel();
            let online = self.online.load(Ordering::SeqCst);
            let worker = tokio::spawn(async move {
                if !online {
                    let _ = done_tx.send(Err(
                        "failed to construct executor: plan model not specified; you must specify a valid model"
                            .to_string(),
                    ));
                } else {
                    let _ = updates_tx.send(SessionUpdateEvent::AgentMessageChunk {
                        session_id: "offline_sid".into(),
                        text: "online-ok".into(),
                    });
                    let _ = done_tx.send(Ok(PromptResult {
                        stop_reason: "end_turn".into(),
                        usage: None,
                        meta: None,
                    }));
                }
            });
            PromptStream::from_channels(updates_rx, done_rx, Some(worker))
        }

        fn session_cancel(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }

        fn session_close<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move { Ok(()) })
        }

        fn authenticate<'a>(&'a self, _method_id: &'a str) -> BoxFuture<'a, Result<Value>> {
            Box::pin(async move { Ok(json!({})) })
        }

        fn logout(&self) -> BoxFuture<'_, Result<Value>> {
            Box::pin(async move { Ok(json!({})) })
        }
    }

    #[tokio::test]
    async fn offline_unconfirmed_model_option_is_not_cached_and_recovers_on_retry() {
        let cfg = PluginConfig {
            auto_failover: false,
            ..Default::default()
        };
        let backend = OfflineModelRecoveryBackend::new(false);
        let backend_ref = Arc::clone(&backend);
        let connector: BackendConnector = Arc::new(move |_, _| {
            let b = Arc::clone(&backend_ref);
            Box::pin(async move { Ok(b as Arc<dyn AcpBackend>) })
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        // Turn 1 while offline: `session_set_config_option` returns empty `configOptions`,
        // prompt fails with `plan model not specified`.
        let c1 = rt.register_turn("off1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("off1", "s_off", "hello"), c1)
            .await;

        let mut err_msg = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::Error { message, .. },
            } = ev
            {
                err_msg = message;
            }
        }
        assert!(err_msg.contains("plan model not specified"), "got: {err_msg}");
        assert!(
            err_msg.contains("no model catalog loaded"),
            "expected connectivity diagnostic hint, got: {err_msg}"
        );

        // Connectivity recovers: Turn 2 on the SAME session must re-send `model` config option.
        backend.online.store(true, Ordering::SeqCst);
        let c2 = rt.register_turn("off2").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("off2", "s_off", "hello"), c2)
            .await;

        let mut reply = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::TextDelta { delta, .. },
            } = ev
            {
                reply.push_str(&delta);
            }
        }
        assert_eq!(reply, "online-ok");

        // Turn 3 on the same session (continuing conversation history): model + effort are now
        // confirmed, so no extra `set_config_option` RPC should fire.
        let calls_after_turn2 = backend.set_config_calls.lock().await.len();
        let c3 = rt.register_turn("off3").await;
        let mut req3 = simple_turn_req("off3", "s_off", "hello");
        req3.messages.push(json!({"role": "assistant", "content": [{"type": "text", "text": "online-ok"}]}));
        req3.messages.push(json!({"role": "user", "content": [{"type": "text", "text": "follow up"}]}));
        Arc::clone(&rt).run_turn(req3, c3).await;

        let calls = backend.set_config_calls.lock().await;
        let model_calls = calls.iter().filter(|(k, _)| k == "model").count();
        assert_eq!(
            model_calls, 2,
            "model option must be sent on offline turn 1 and retried on recovered turn 2, not skipped or repeated on turn 3: {calls:?}"
        );
        assert_eq!(
            calls.len(),
            calls_after_turn2,
            "confirmed model and effort must not trigger redundant set_config_option RPCs on turn 3: {calls:?}"
        );
    }

    #[tokio::test]
    async fn model_set_config_error_is_surfaced_when_prompt_fails() {
        let cfg = PluginConfig {
            auto_failover: false,
            ..Default::default()
        };
        let backend = OfflineModelRecoveryBackend::new(true);
        let backend_ref = Arc::clone(&backend);
        let connector: BackendConnector = Arc::new(move |_, _| {
            let b = Arc::clone(&backend_ref);
            Box::pin(async move { Ok(b as Arc<dyn AcpBackend>) })
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let c1 = rt.register_turn("err1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("err1", "s_err", "hello"), c1)
            .await;

        let mut err_msg = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::Error { message, .. },
            } = ev
            {
                err_msg = message;
            }
        }
        assert!(err_msg.contains("plan model not specified"), "got: {err_msg}");
        assert!(
            err_msg.contains("dial tcp 172.217.114.4:443: i/o timeout"),
            "expected underlying set_config_option error to be surfaced, got: {err_msg}"
        );
    }

    struct CancellationRaceBackend {
        alive: AtomicBool,
        cancelling: Arc<AtomicBool>,
        cancel_notify: Arc<tokio::sync::Notify>,
        prompt_started: Arc<tokio::sync::Notify>,
        start_prompt_calls: AtomicUsize,
        reject_first_n_as_cancelling: usize,
        mcp_servers: Mutex<Vec<McpHttpServer>>,
        trigger_mcp_tool_on_first_prompt: bool,
        first_mcp_response: Arc<Mutex<Option<Value>>>,
    }

    impl CancellationRaceBackend {
        fn new(trigger_mcp_tool_on_first_prompt: bool, reject_first_n: usize) -> Arc<Self> {
            Arc::new(Self {
                alive: AtomicBool::new(true),
                cancelling: Arc::new(AtomicBool::new(false)),
                cancel_notify: Arc::new(tokio::sync::Notify::new()),
                prompt_started: Arc::new(tokio::sync::Notify::new()),
                start_prompt_calls: AtomicUsize::new(0),
                reject_first_n_as_cancelling: reject_first_n,
                mcp_servers: Mutex::new(Vec::new()),
                trigger_mcp_tool_on_first_prompt,
                first_mcp_response: Arc::new(Mutex::new(None)),
            })
        }
    }

    impl AcpBackend for CancellationRaceBackend {
        fn init_info(&self) -> &InitializeResult {
            static INIT: std::sync::LazyLock<InitializeResult> =
                std::sync::LazyLock::new(|| InitializeResult {
                    protocol_version: 1,
                    agent_info: None,
                    auth_methods: vec![],
                    agent_capabilities: Value::Null,
                });
            &INIT
        }

        fn is_alive(&self) -> BoxFuture<'_, bool> {
            Box::pin(async move { self.alive.load(Ordering::SeqCst) })
        }

        fn shutdown(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.alive.store(false, Ordering::SeqCst);
            })
        }

        fn session_new<'a>(
            &'a self,
            _cwd: &'a Path,
            mcp_servers: Vec<McpHttpServer>,
            _system_prompt_append: Option<&'a str>,
        ) -> BoxFuture<'a, Result<SessionNewResult>> {
            Box::pin(async move {
                *self.mcp_servers.lock().await = mcp_servers;
                Ok(SessionNewResult {
                    session_id: "cancel_sid".into(),
                    models: None,
                    modes: None,
                    config_options: vec![ConfigOption {
                        id: "model".into(),
                        name: "Model".into(),
                        category: None,
                        kind: None,
                        current_value: Some("gemini-4-neon".into()),
                        options: vec![],
                    }],
                    meta: None,
                })
            })
        }

        fn session_set_config_option<'a>(
            &'a self,
            _session_id: &'a str,
            _config_id: &'a str,
            value: &'a str,
        ) -> BoxFuture<'a, Result<Vec<ConfigOption>>> {
            let v = value.to_string();
            Box::pin(async move {
                Ok(vec![ConfigOption {
                    id: "model".into(),
                    name: "Model".into(),
                    category: None,
                    kind: None,
                    current_value: Some(v),
                    options: vec![],
                }])
            })
        }

        fn start_prompt(&self, session_id: String, _prompt_blocks: Vec<Value>) -> PromptStream {
            let (updates_tx, updates_rx) = mpsc::unbounded_channel();
            let (done_tx, done_rx) = oneshot::channel();
            let call_num = self.start_prompt_calls.fetch_add(1, Ordering::SeqCst) + 1;

            if call_num <= self.reject_first_n_as_cancelling
                || self.cancelling.load(Ordering::SeqCst)
            {
                let sid = session_id.clone();
                let worker = tokio::spawn(async move {
                    let _ = done_tx.send(Err(format!(
                        "ACP RPC error on session/prompt (code -32603): Can't add this prompt to session {sid}: the running prompt is being cancelled; wait for it to finish, then send this prompt again"
                    )));
                });
                return PromptStream::from_channels(updates_rx, done_rx, Some(worker));
            }

            let cancelling = Arc::clone(&self.cancelling);
            let cancel_notify = Arc::clone(&self.cancel_notify);
            let prompt_started = Arc::clone(&self.prompt_started);
            let trigger_tool = self.trigger_mcp_tool_on_first_prompt && call_num == 1;
            let mcp_servers = self
                .mcp_servers
                .try_lock()
                .ok()
                .map(|g| g.clone())
                .unwrap_or_default();
            let first_mcp_response = Arc::clone(&self.first_mcp_response);

            let worker = tokio::spawn(async move {
                if trigger_tool && !mcp_servers.is_empty() {
                    let srv = &mcp_servers[0];
                    let auth = srv.headers[0].value.clone();
                    let client = reqwest::Client::new();
                    let resp: Value = client
                        .post(&srv.url)
                        .header("Authorization", auth)
                        .json(&json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "tools/call",
                            "params": { "name": "write", "arguments": { "path": "a.ts" } }
                        }))
                        .send()
                        .await
                        .unwrap()
                        .json()
                        .await
                        .unwrap();
                    *first_mcp_response.lock().await = Some(resp);
                    // Wait for cancellation unwind to finish (simulates `agy acp` cancelling)
                    if cancelling.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        cancelling.store(false, Ordering::SeqCst);
                    }
                    let _ = done_tx.send(Ok(PromptResult {
                        stop_reason: "cancelled".into(),
                        usage: None,
                        meta: None,
                    }));
                    return;
                }

                if call_num == 1 && !trigger_tool {
                    prompt_started.notify_one();
                    cancel_notify.notified().await;
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    cancelling.store(false, Ordering::SeqCst);
                    let _ = done_tx.send(Ok(PromptResult {
                        stop_reason: "cancelled".into(),
                        usage: None,
                        meta: None,
                    }));
                    return;
                }

                let _ = updates_tx.send(SessionUpdateEvent::AgentMessageChunk {
                    session_id,
                    text: "next-turn-ok".into(),
                });
                let _ = done_tx.send(Ok(PromptResult {
                    stop_reason: "end_turn".into(),
                    usage: None,
                    meta: None,
                }));
            });

            PromptStream::from_channels(updates_rx, done_rx, Some(worker))
        }

        fn session_cancel(&self, _session_id: &str) -> Result<()> {
            self.cancelling.store(true, Ordering::SeqCst);
            self.cancel_notify.notify_waiters();
            Ok(())
        }

        fn session_close<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move { Ok(()) })
        }

        fn authenticate<'a>(&'a self, _method_id: &'a str) -> BoxFuture<'a, Result<Value>> {
            Box::pin(async move { Ok(json!({})) })
        }

        fn logout(&self) -> BoxFuture<'_, Result<Value>> {
            Box::pin(async move { Ok(json!({})) })
        }
    }

    #[tokio::test]
    async fn cancel_then_immediate_next_turn_waits_for_cancellation_to_settle() {
        let cfg = PluginConfig {
            auto_failover: false,
            ..Default::default()
        };
        let backend = CancellationRaceBackend::new(false, 0);
        let backend_ref = Arc::clone(&backend);
        let connector: BackendConnector = Arc::new(move |_, _| {
            let b = Arc::clone(&backend_ref);
            Box::pin(async move { Ok(b as Arc<dyn AcpBackend>) })
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let c1 = rt.register_turn("cancel1").await;
        let rt1 = Arc::clone(&rt);
        let t1 = tokio::spawn(async move {
            rt1.run_turn(simple_turn_req("cancel1", "s_cancel", "first"), c1)
                .await;
        });

        backend.prompt_started.notified().await;
        rt.cancel_turn("cancel1").await;
        t1.await.unwrap();

        // Drain turn 1 abort event
        let mut saw_abort = false;
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::Error { aborted: true, .. },
            } = ev
            {
                saw_abort = true;
            }
        }
        assert!(saw_abort, "turn 1 should abort immediately on cancel");

        // Immediately issue turn 2 on the same session while turn 1 is still cancelling on ACP
        let c2 = rt.register_turn("cancel2").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("cancel2", "s_cancel", "second"), c2)
            .await;

        let mut text = String::new();
        let mut errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TextDelta { delta, .. },
                } => text.push_str(&delta),
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::Error { message, .. },
                } => errors.push(message),
                _ => {}
            }
        }
        assert!(errors.is_empty(), "turn 2 must not fail: {errors:?}");
        assert_eq!(text, "next-turn-ok");
        assert_eq!(
            backend.start_prompt_calls.load(Ordering::SeqCst),
            2,
            "turn 2 must wait for turn 1 cancellation to settle and succeed on its first start_prompt"
        );
    }

    #[tokio::test]
    async fn injected_rule_during_tool_batch_cancels_without_unblocking_mcp_call() {
        let cfg = PluginConfig {
            auto_failover: false,
            ..Default::default()
        };
        let backend = CancellationRaceBackend::new(true, 0);
        let backend_ref = Arc::clone(&backend);
        let connector: BackendConnector = Arc::new(move |_, _| {
            let b = Arc::clone(&backend_ref);
            Box::pin(async move { Ok(b as Arc<dyn AcpBackend>) })
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let write_tool = OmpToolDef {
            name: "write".into(),
            description: "Write file".into(),
            parameters: json!({"type": "object"}),
        };

        let mut req1 = simple_turn_req("rule1", "s_rule", "write a.ts");
        req1.tools = Some(vec![write_tool.clone()]);
        let first_user_msg = req1.messages[0].clone();
        let c1 = rt.register_turn("rule1").await;
        Arc::clone(&rt).run_turn(req1, c1).await;

        let mut tool_call_id = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::ToolCall { id, .. },
            } = ev
            {
                tool_call_id = id;
            }
        }
        assert!(!tool_call_id.is_empty(), "expected bridged tool call");

        // Turn 2 sends both toolResult and an injected rule message (non-toolResult)
        let mut req2 = simple_turn_req("rule2", "s_rule", "write a.ts");
        req2.tools = Some(vec![write_tool]);
        req2.messages = vec![
            first_user_msg,
            json!({"role": "assistant", "content": [{"type": "toolCall", "id": tool_call_id, "name": "write"}]}),
            json!({"role": "toolResult", "toolCallId": tool_call_id, "content": [{"type": "text", "text": "wrote a.ts"}]}),
            json!({"role": "user", "content": [{"type": "text", "text": "Injecting 3 rules: ts-no-any"}]}),
        ];
        let c2 = rt.register_turn("rule2").await;
        Arc::clone(&rt).run_turn(req2, c2).await;

        let mut text = String::new();
        let mut errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TextDelta { delta, .. },
                } => text.push_str(&delta),
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::Error { message, .. },
                } => errors.push(message),
                _ => {}
            }
        }
        assert!(errors.is_empty(), "turn 2 must not fail: {errors:?}");
        assert_eq!(text, "next-turn-ok");
        assert_eq!(backend.start_prompt_calls.load(Ordering::SeqCst), 2);

        // Verify the stale bridged MCP call received an error (interrupted), not the toolResult!
        let mcp_resp = backend
            .first_mcp_response
            .lock()
            .await
            .clone()
            .expect("first MCP call should have completed");
        assert_eq!(
            mcp_resp.pointer("/result/isError").and_then(|v| v.as_bool()),
            Some(true),
            "stale MCP call must be failed instead of resolved with toolResult before cancelling: {mcp_resp}"
        );
    }

    #[tokio::test]
    async fn session_prompt_retries_when_acp_reports_prompt_still_being_cancelled() {
        let cfg = PluginConfig {
            auto_failover: false,
            ..Default::default()
        };
        let backend = CancellationRaceBackend::new(false, 2);
        let backend_ref = Arc::clone(&backend);
        let connector: BackendConnector = Arc::new(move |_, _| {
            let b = Arc::clone(&backend_ref);
            Box::pin(async move { Ok(b as Arc<dyn AcpBackend>) })
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let c1 = rt.register_turn("retry1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("retry1", "s_retry", "hello"), c1)
            .await;

        let mut text = String::new();
        let mut errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TextDelta { delta, .. },
                } => text.push_str(&delta),
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::Error { message, .. },
                } => errors.push(message),
                _ => {}
            }
        }
        assert!(errors.is_empty(), "transient cancelling error must be retried transparently: {errors:?}");
        assert_eq!(text, "next-turn-ok");
        assert_eq!(backend.start_prompt_calls.load(Ordering::SeqCst), 3);
    }

    enum StallMode {
        HangSilent,
        ThinkingThenHang,
        TextThenHang,
        OkReply(String),
        ToolProgressThenReply,
    }

    struct StallTestBackend {
        init: InitializeResult,
        alive: AtomicBool,
        shutdown_count: Arc<AtomicUsize>,
        mode: StallMode,
    }

    impl StallTestBackend {
        fn new(mode: StallMode, shutdown_count: Arc<AtomicUsize>) -> Arc<Self> {
            Arc::new(Self {
                init: InitializeResult {
                    protocol_version: 1,
                    agent_capabilities: json!({}),
                    agent_info: Some(AgentInfo {
                        name: "StallTest ACP".into(),
                        version: "1.0.0".into(),
                    }),
                    auth_methods: vec![],
                },
                alive: AtomicBool::new(true),
                shutdown_count,
                mode,
            })
        }
    }

    impl AcpBackend for StallTestBackend {
        fn init_info(&self) -> &InitializeResult {
            &self.init
        }

        fn is_alive(&self) -> BoxFuture<'_, bool> {
            Box::pin(async move { self.alive.load(Ordering::SeqCst) })
        }

        fn shutdown(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.alive.store(false, Ordering::SeqCst);
                self.shutdown_count.fetch_add(1, Ordering::SeqCst);
            })
        }

        fn session_new<'a>(
            &'a self,
            _cwd: &'a Path,
            _mcp_servers: Vec<McpHttpServer>,
            _system_prompt_append: Option<&'a str>,
        ) -> BoxFuture<'a, Result<SessionNewResult>> {
            Box::pin(async move {
                Ok(SessionNewResult {
                    session_id: "stall_sid".to_string(),
                    config_options: vec![ConfigOption {
                        id: "model".into(),
                        name: "Model".into(),
                        category: Some("model".into()),
                        kind: None,
                        current_value: Some("gemini-4-neon".into()),
                        options: vec![],
                    }],
                    models: None,
                    modes: None,
                    meta: None,
                })
            })
        }

        fn session_set_config_option<'a>(
            &'a self,
            _session_id: &'a str,
            _config_id: &'a str,
            _value: &'a str,
        ) -> BoxFuture<'a, Result<Vec<ConfigOption>>> {
            Box::pin(async move { Ok(vec![]) })
        }

        fn start_prompt(&self, session_id: String, _prompt: Vec<Value>) -> PromptStream {
            let (updates_tx, updates_rx) = mpsc::unbounded_channel();
            let (_done_tx, done_rx) = oneshot::channel();

            let worker = match &self.mode {
                StallMode::HangSilent => tokio::spawn(async move {
                    let _keep = (updates_tx, _done_tx);
                    std::future::pending::<()>().await;
                }),
                StallMode::ThinkingThenHang => tokio::spawn(async move {
                    let _ = updates_tx.send(SessionUpdateEvent::AgentThoughtChunk {
                        session_id,
                        text: "pondering deeply...".to_string(),
                    });
                    let _keep = (updates_tx, _done_tx);
                    std::future::pending::<()>().await;
                }),
                StallMode::TextThenHang => tokio::spawn(async move {
                    let _ = updates_tx.send(SessionUpdateEvent::AgentMessageChunk {
                        session_id,
                        text: "partial answer".to_string(),
                    });
                    let _keep = (updates_tx, _done_tx);
                    std::future::pending::<()>().await;
                }),
                StallMode::OkReply(reply) => {
                    let reply = reply.clone();
                    tokio::spawn(async move {
                        let _ = updates_tx.send(SessionUpdateEvent::AgentMessageChunk {
                            session_id,
                            text: reply,
                        });
                        let _ = _done_tx.send(Ok(PromptResult {
                            stop_reason: "end_turn".to_string(),
                            usage: None,
                            meta: None,
                        }));
                    })
                }
                StallMode::ToolProgressThenReply => tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let _ = updates_tx.send(SessionUpdateEvent::ToolCall {
                        session_id: session_id.clone(),
                        info: AcpToolCallInfo {
                            tool_call_id: "tc1".into(),
                            name: "omp_e6036912__edit".into(),
                            args: json!({}),
                            raw_input: json!({}),
                            status: Some("in_progress".into()),
                            kind: None,
                            title: None,
                            raw_output: None,
                            content: None,
                        },
                    });
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let _ = updates_tx.send(SessionUpdateEvent::ToolCallUpdate {
                        session_id: session_id.clone(),
                        info: AcpToolCallInfo {
                            tool_call_id: "tc2".into(),
                            name: "mcp__omp__bash".into(),
                            args: json!({}),
                            raw_input: json!({}),
                            status: Some("in_progress".into()),
                            kind: None,
                            title: None,
                            raw_output: None,
                            content: None,
                        },
                    });
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let _ = updates_tx.send(SessionUpdateEvent::AgentMessageChunk {
                        session_id,
                        text: "progress-ok".to_string(),
                    });
                    let _ = _done_tx.send(Ok(PromptResult {
                        stop_reason: "end_turn".to_string(),
                        usage: None,
                        meta: None,
                    }));
                }),
            };

            PromptStream::from_channels(updates_rx, done_rx, Some(worker))
        }

        fn session_cancel(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }

        fn session_close<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move { Ok(()) })
        }

        fn authenticate<'a>(&'a self, _method_id: &'a str) -> BoxFuture<'a, Result<Value>> {
            Box::pin(async move { Ok(json!({})) })
        }

        fn logout(&self) -> BoxFuture<'_, Result<Value>> {
            Box::pin(async move { Ok(json!({})) })
        }
    }

    #[tokio::test]
    async fn watchdog_silent_stall_without_visible_text_auto_retries_once_and_succeeds() {
        let spawns = Arc::new(AtomicUsize::new(0));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let spawns_c = Arc::clone(&spawns);
        let shutdowns_c = Arc::clone(&shutdowns);

        let connector: BackendConnector = Arc::new(move |_, _| {
            let n = spawns_c.fetch_add(1, Ordering::SeqCst);
            let sd = Arc::clone(&shutdowns_c);
            Box::pin(async move {
                let mode = if n == 0 {
                    StallMode::HangSilent
                } else {
                    StallMode::OkReply("recovered-after-stall".into())
                };
                Ok(StallTestBackend::new(mode, sd) as Arc<dyn AcpBackend>)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();
        rt.set_idle_stall_timeout_for_test(Some(Duration::from_millis(40)));

        let c = rt.register_turn("stall-1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("stall-1", "s_stall1", "hello"), c)
            .await;

        let mut retrying_events = 0usize;
        let mut text = String::new();
        let mut errors = Vec::new();
        let mut done = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TurnProgress { phase, tool_name, .. },
                } if phase == "retrying" && tool_name.is_none() => retrying_events += 1,
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TextDelta { delta, .. },
                } => text.push_str(&delta),
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::Done { .. },
                } => done = true,
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::Error { message, .. },
                } => errors.push(message),
                _ => {}
            }
        }

        assert_eq!(spawns.load(Ordering::SeqCst), 2, "wedged backend must be replaced");
        assert!(shutdowns.load(Ordering::SeqCst) >= 1, "wedged backend must be shut down");
        assert_eq!(retrying_events, 1);
        assert_eq!(text, "recovered-after-stall");
        assert!(done);
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    }

    #[tokio::test]
    async fn watchdog_silent_stall_after_thinking_only_auto_retries_once_and_succeeds() {
        let spawns = Arc::new(AtomicUsize::new(0));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let spawns_c = Arc::clone(&spawns);
        let shutdowns_c = Arc::clone(&shutdowns);

        let connector: BackendConnector = Arc::new(move |_, _| {
            let n = spawns_c.fetch_add(1, Ordering::SeqCst);
            let sd = Arc::clone(&shutdowns_c);
            Box::pin(async move {
                let mode = if n == 0 {
                    StallMode::ThinkingThenHang
                } else {
                    StallMode::OkReply("final-answer".into())
                };
                Ok(StallTestBackend::new(mode, sd) as Arc<dyn AcpBackend>)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();
        rt.set_idle_stall_timeout_for_test(Some(Duration::from_millis(40)));

        let c = rt.register_turn("stall-think").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("stall-think", "s_stall_think", "hello"), c)
            .await;

        let mut saw_thinking = false;
        let mut saw_retrying = false;
        let mut text = String::new();
        let mut errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::ThinkingDelta { .. },
                } => saw_thinking = true,
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TurnProgress { phase, .. },
                } if phase == "retrying" => saw_retrying = true,
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TextDelta { delta, .. },
                } => text.push_str(&delta),
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::Error { message, .. },
                } => errors.push(message),
                _ => {}
            }
        }

        assert_eq!(spawns.load(Ordering::SeqCst), 2);
        assert!(saw_thinking);
        assert!(saw_retrying);
        assert_eq!(text, "final-answer");
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    }

    #[tokio::test]
    async fn watchdog_silent_stall_after_visible_text_fails_without_retrying() {
        let spawns = Arc::new(AtomicUsize::new(0));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let spawns_c = Arc::clone(&spawns);
        let shutdowns_c = Arc::clone(&shutdowns);

        let connector: BackendConnector = Arc::new(move |_, _| {
            spawns_c.fetch_add(1, Ordering::SeqCst);
            let sd = Arc::clone(&shutdowns_c);
            Box::pin(async move {
                Ok(StallTestBackend::new(StallMode::TextThenHang, sd) as Arc<dyn AcpBackend>)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();
        rt.set_idle_stall_timeout_for_test(Some(Duration::from_millis(40)));

        let c = rt.register_turn("stall-text").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("stall-text", "s_stall_text", "hello"), c)
            .await;

        let mut saw_retrying = false;
        let mut errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TurnProgress { phase, .. },
                } if phase == "retrying" => saw_retrying = true,
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::Error { message, aborted, .. },
                } => {
                    assert!(!aborted);
                    errors.push(message);
                }
                _ => {}
            }
        }

        assert_eq!(spawns.load(Ordering::SeqCst), 1, "must not retry after visible text");
        assert!(!saw_retrying);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("stream stalled upstream"), "got: {}", errors[0]);
        assert!(!errors[0].contains("after auto-retry"), "got: {}", errors[0]);
    }

    #[tokio::test]
    async fn watchdog_silent_stall_that_stalls_again_on_retry_fails_cleanly() {
        let spawns = Arc::new(AtomicUsize::new(0));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let spawns_c = Arc::clone(&spawns);
        let shutdowns_c = Arc::clone(&shutdowns);

        let connector: BackendConnector = Arc::new(move |_, _| {
            spawns_c.fetch_add(1, Ordering::SeqCst);
            let sd = Arc::clone(&shutdowns_c);
            Box::pin(async move {
                Ok(StallTestBackend::new(StallMode::HangSilent, sd) as Arc<dyn AcpBackend>)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();
        rt.set_idle_stall_timeout_for_test(Some(Duration::from_millis(35)));

        let c = rt.register_turn("stall-twice").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("stall-twice", "s_stall_twice", "hello"), c)
            .await;

        let mut retrying_count = 0usize;
        let mut errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TurnProgress { phase, .. },
                } if phase == "retrying" => retrying_count += 1,
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::Error { message, aborted, .. },
                } => {
                    assert!(!aborted);
                    errors.push(message);
                }
                _ => {}
            }
        }

        assert_eq!(spawns.load(Ordering::SeqCst), 2, "should retry once then stop");
        assert_eq!(retrying_count, 1);
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].contains("after auto-retry"),
            "expected retry-exhausted message, got: {}",
            errors[0]
        );
    }

    struct HangingSessionNewBackend {
        init: InitializeResult,
        entered: Arc<tokio::sync::Notify>,
    }

    impl AcpBackend for HangingSessionNewBackend {
        fn init_info(&self) -> &InitializeResult {
            &self.init
        }

        fn is_alive(&self) -> BoxFuture<'_, bool> {
            Box::pin(async { true })
        }

        fn shutdown(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }

        fn session_new<'a>(
            &'a self,
            _cwd: &'a Path,
            _mcp_servers: Vec<McpHttpServer>,
            _system_prompt_append: Option<&'a str>,
        ) -> BoxFuture<'a, Result<SessionNewResult>> {
            Box::pin(async move {
                self.entered.notify_waiters();
                std::future::pending::<Result<SessionNewResult>>().await
            })
        }

        fn session_set_config_option<'a>(
            &'a self,
            _session_id: &'a str,
            _config_id: &'a str,
            _value: &'a str,
        ) -> BoxFuture<'a, Result<Vec<ConfigOption>>> {
            Box::pin(async { Ok(vec![]) })
        }

        fn start_prompt(&self, _session_id: String, _prompt: Vec<Value>) -> PromptStream {
            unreachable!("start_prompt should never be called when cancelled in session_new")
        }

        fn session_cancel(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }

        fn session_close<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, Result<()>> {
            Box::pin(async { Ok(()) })
        }

        fn authenticate<'a>(&'a self, _method_id: &'a str) -> BoxFuture<'a, Result<Value>> {
            Box::pin(async { Ok(json!({})) })
        }

        fn logout(&self) -> BoxFuture<'_, Result<Value>> {
            Box::pin(async { Ok(json!({})) })
        }
    }

    #[tokio::test]
    async fn cancel_during_session_new_returns_aborted_immediately() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_c = Arc::clone(&entered);

        let connector: BackendConnector = Arc::new(move |_, _| {
            let entered = Arc::clone(&entered_c);
            Box::pin(async move {
                Ok(Arc::new(HangingSessionNewBackend {
                    init: InitializeResult {
                        protocol_version: 1,
                        agent_capabilities: json!({}),
                        agent_info: None,
                        auth_methods: vec![],
                    },
                    entered,
                }) as Arc<dyn AcpBackend>)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();

        let entered_wait = entered.notified();
        let cancel_rx = rt.register_turn("cancel-sn").await;
        let rt_clone = Arc::clone(&rt);
        let handle = tokio::spawn(async move {
            rt_clone
                .run_turn(simple_turn_req("cancel-sn", "s_cancel_sn", "hello"), cancel_rx)
                .await;
        });

        tokio::time::timeout(Duration::from_millis(200), entered_wait)
            .await
            .expect("session_new should be entered");
        rt.cancel_turn("cancel-sn").await;

        tokio::time::timeout(Duration::from_millis(200), handle)
            .await
            .expect("run_turn must abort immediately without waiting for session_new")
            .unwrap();

        let mut saw_aborted = false;
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::Error { aborted: true, .. },
            } = ev
            {
                saw_aborted = true;
            }
        }
        assert!(saw_aborted, "expected Aborted error event");
    }

    #[tokio::test]
    async fn tool_call_and_update_emit_turn_progress_and_reset_idle_watchdog() {
        let spawns = Arc::new(AtomicUsize::new(0));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let spawns_c = Arc::clone(&spawns);
        let shutdowns_c = Arc::clone(&shutdowns);

        let connector: BackendConnector = Arc::new(move |_, _| {
            spawns_c.fetch_add(1, Ordering::SeqCst);
            let sd = Arc::clone(&shutdowns_c);
            Box::pin(async move {
                Ok(StallTestBackend::new(StallMode::ToolProgressThenReply, sd)
                    as Arc<dyn AcpBackend>)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();
        // Total turn takes ~75ms (25ms + 25ms + 25ms), which exceeds 55ms unless
        // ToolCall / ToolCallUpdate events reset the watchdog's last_activity timestamp.
        rt.set_idle_stall_timeout_for_test(Some(Duration::from_millis(55)));

        let c = rt.register_turn("prog-1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("prog-1", "s_prog1", "hello"), c)
            .await;

        let mut progress_tools = Vec::new();
        let mut text = String::new();
        let mut errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TurnProgress { phase, tool_name, .. },
                } if phase == "tool_call" => progress_tools.push(tool_name),
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::TextDelta { delta, .. },
                } => text.push_str(&delta),
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::Error { message, .. },
                } => errors.push(message),
                _ => {}
            }
        }

        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert_eq!(
            progress_tools,
            vec![Some("edit".to_string()), Some("bash".to_string())]
        );
        assert_eq!(text, "progress-ok");
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    }

    #[tokio::test]
    async fn warm_acp_session_survives_omp_image_omission_and_spotlight_trimming_but_resets_on_edit()
    {
        let backend = FakeBackend::new(true);
        let backend_ref = Arc::clone(&backend);
        let connector: BackendConnector = Arc::new(move |_, _| {
            let b = Arc::clone(&backend_ref);
            Box::pin(async move { Ok(b as Arc<dyn AcpBackend>) })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();

        let read_tool = OmpToolDef {
            name: "read".into(),
            description: "Read file".into(),
            parameters: json!({"type": "object"}),
        };

        // Turn 1: user message with an image triggers a bridged MCP `read` call and pauses in-flight.
        let req1 = TurnRequest {
            turn_id: "cache-t1".into(),
            session_id: "s_cache_warm".into(),
            model_id: "gemini-4-neon".into(),
            reasoning: None,
            disable_reasoning: false,
            cwd: None,
            system_prompt: Some(json!("Sys")),
            use_cached_system_prompt: false,
            tools: Some(vec![read_tool]),
            use_cached_tools: false,
            tool_choice: None,
            ephemeral: false,
            messages: vec![json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "inspect this file"},
                    {"type": "image", "data": "OLD_SCREENSHOT_BASE64", "mimeType": "image/webp"}
                ]
            })],
        };
        let c1 = rt.register_turn("cache-t1").await;
        Arc::clone(&rt).run_turn(req1, c1).await;

        let mut tc_id = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::ToolCall { id, .. },
            } = ev
            {
                tc_id = id;
            }
        }
        assert!(!tc_id.is_empty(), "expected bridged MCP tool call");
        assert_eq!(backend.session_counter.load(Ordering::SeqCst), 1);

        // Turn 2: OMP omits the older user image (provider image limit) while returning the toolResult
        // for the paused bridged call. Must reuse `fake_sid_1` without tearing down the in-flight bridge.
        let req2 = TurnRequest {
            turn_id: "cache-t2".into(),
            session_id: "s_cache_warm".into(),
            model_id: "gemini-4-neon".into(),
            reasoning: None,
            disable_reasoning: false,
            cwd: None,
            system_prompt: None,
            use_cached_system_prompt: true,
            tools: None,
            use_cached_tools: true,
            tool_choice: None,
            ephemeral: false,
            messages: vec![
                json!({
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "inspect this file"},
                        {"type": "text", "text": "[1 image omitted: provider image limit]"}
                    ]
                }),
                json!({
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "checking"},
                        {"type": "toolCall", "id": tc_id, "name": "read", "arguments": {"path": "README.md"}}
                    ]
                }),
                json!({
                    "role": "toolResult",
                    "toolCallId": tc_id,
                    "toolName": "read",
                    "isError": false,
                    "content": [{"type": "text", "text": "full readme contents"}]
                }),
            ],
        };
        let c2 = rt.register_turn("cache-t2").await;
        Arc::clone(&rt).run_turn(req2, c2).await;

        let mut t2_done = false;
        let mut t2_errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::Done { stop_reason, .. },
                } if stop_reason == "stop" => t2_done = true,
                OutboundEvent::TurnEvent {
                    payload: TurnStreamEvent::Error { message, .. },
                } => t2_errors.push(message),
                _ => {}
            }
        }
        assert!(t2_done, "turn 2 should complete on the resumed ACP prompt");
        assert!(t2_errors.is_empty(), "unexpected errors: {t2_errors:?}");
        assert_eq!(
            backend.session_counter.load(Ordering::SeqCst),
            1,
            "image omission must NOT tear down the warm ACP session"
        );

        // Turn 3: OMP also Spotlight-trims the historical toolResult and strips assistant thinking.
        // Still must reuse `fake_sid_1`.
        let req3 = TurnRequest {
            turn_id: "cache-t3".into(),
            session_id: "s_cache_warm".into(),
            model_id: "gemini-4-neon".into(),
            reasoning: None,
            disable_reasoning: false,
            cwd: None,
            system_prompt: None,
            use_cached_system_prompt: true,
            tools: None,
            use_cached_tools: true,
            tool_choice: None,
            ephemeral: false,
            messages: vec![
                json!({
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "inspect this file"},
                        {"type": "text", "text": "[1 image omitted: provider image limit]"}
                    ]
                }),
                json!({
                    "role": "assistant",
                    "content": [
                        {"type": "toolCall", "id": tc_id, "name": "read", "arguments": {"path": "README.md"}}
                    ]
                }),
                json!({
                    "role": "toolResult",
                    "toolCallId": tc_id,
                    "toolName": "read",
                    "isError": false,
                    "content": [{"type": "text", "text": "[display only: compacted/trimmed; verbatim: local://1.log]\n[cut: local://1.log]"}]
                }),
                json!({
                    "role": "assistant",
                    "content": [{"type": "text", "text": "File read successfully."}]
                }),
                json!({
                    "role": "user",
                    "content": [{"type": "text", "text": "follow-up question"}]
                }),
            ],
        };
        let c3 = rt.register_turn("cache-t3").await;
        Arc::clone(&rt).run_turn(req3, c3).await;
        while rx.try_recv().is_ok() {}
        assert_eq!(
            backend.session_counter.load(Ordering::SeqCst),
            1,
            "Spotlight trimming and thinking stripping must NOT tear down the warm ACP session"
        );

        // Turn 4: Genuine user prompt edit at index 0 MUST tear down and create a fresh session.
        let req4 = TurnRequest {
            turn_id: "cache-t4".into(),
            session_id: "s_cache_warm".into(),
            model_id: "gemini-4-neon".into(),
            reasoning: None,
            disable_reasoning: false,
            cwd: None,
            system_prompt: None,
            use_cached_system_prompt: true,
            tools: None,
            use_cached_tools: true,
            tool_choice: None,
            ephemeral: false,
            messages: vec![json!({
                "role": "user",
                "content": [{"type": "text", "text": "completely different branched prompt"}]
            })],
        };
        let c4 = rt.register_turn("cache-t4").await;
        Arc::clone(&rt).run_turn(req4, c4).await;
        assert_eq!(
            backend.session_counter.load(Ordering::SeqCst),
            2,
            "genuine rewind/edit must rebuild a fresh ACP session"
        );
    }

    #[tokio::test]
    async fn backend_replaced_during_session_new_on_same_account_retries_cleanly() {
        struct GatedSessionNewBackend {
            inner: Arc<FakeBackend>,
            entered_tx: Mutex<Option<oneshot::Sender<()>>>,
            release_rx: Mutex<Option<oneshot::Receiver<()>>>,
        }

        impl AcpBackend for GatedSessionNewBackend {
            fn init_info(&self) -> &InitializeResult {
                self.inner.init_info()
            }
            fn is_alive(&self) -> BoxFuture<'_, bool> {
                self.inner.is_alive()
            }
            fn shutdown(&self) -> BoxFuture<'_, ()> {
                self.inner.shutdown()
            }
            fn session_new<'a>(
                &'a self,
                cwd: &'a Path,
                mcp_servers: Vec<McpHttpServer>,
                system_prompt_append: Option<&'a str>,
            ) -> BoxFuture<'a, Result<SessionNewResult>> {
                Box::pin(async move {
                    if let Some(tx) = self.entered_tx.lock().await.take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.release_rx.lock().await.take() {
                        let _ = rx.await;
                    }
                    self.inner
                        .session_new(cwd, mcp_servers, system_prompt_append)
                        .await
                })
            }
            fn session_set_config_option<'a>(
                &'a self,
                session_id: &'a str,
                config_id: &'a str,
                value: &'a str,
            ) -> BoxFuture<'a, Result<Vec<ConfigOption>>> {
                self.inner
                    .session_set_config_option(session_id, config_id, value)
            }
            fn start_prompt(&self, session_id: String, prompt_blocks: Vec<Value>) -> PromptStream {
                self.inner.start_prompt(session_id, prompt_blocks)
            }
            fn session_cancel(&self, session_id: &str) -> Result<()> {
                self.inner.session_cancel(session_id)
            }
            fn session_close<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Result<()>> {
                self.inner.session_close(session_id)
            }
            fn authenticate<'a>(&'a self, method_id: &'a str) -> BoxFuture<'a, Result<Value>> {
                self.inner.authenticate(method_id)
            }
            fn logout(&self) -> BoxFuture<'_, Result<Value>> {
                self.inner.logout()
            }
        }

        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let b1: Arc<dyn AcpBackend> = Arc::new(GatedSessionNewBackend {
            inner: FakeBackend::new(false),
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(Some(release_rx)),
        });
        let b1_for_reset = Arc::clone(&b1);
        let b2_inner = FakeBackend::new(false);
        let b2: Arc<dyn AcpBackend> = Arc::clone(&b2_inner) as Arc<dyn AcpBackend>;

        let call_num = Arc::new(AtomicUsize::new(0));
        let call_num_clone = Arc::clone(&call_num);
        let connector: BackendConnector = Arc::new(move |_cfg, _perm| {
            let n = call_num_clone.fetch_add(1, Ordering::SeqCst);
            let chosen = if n == 0 {
                Arc::clone(&b1)
            } else {
                Arc::clone(&b2)
            };
            Box::pin(async move { Ok(chosen) })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();

        let req = TurnRequest {
            turn_id: "t-replace".into(),
            session_id: "s-replace".into(),
            model_id: "gemini-4-neon".into(),
            reasoning: None,
            disable_reasoning: false,
            cwd: None,
            system_prompt: None,
            use_cached_system_prompt: false,
            tools: Some(vec![]),
            use_cached_tools: false,
            tool_choice: None,
            ephemeral: false,
            messages: vec![json!({"role": "user", "content": [{"type": "text", "text": "hello"}]})],
        };
        let cancel_rx = rt.register_turn("t-replace").await;
        let rt_clone = Arc::clone(&rt);
        let turn_task = tokio::spawn(async move {
            rt_clone.run_turn(req, cancel_rx).await;
        });

        // Wait until `session_new` on b1 is in flight, simulate a sibling stall reset on the SAME
        // account (`default`), then release b1's `session_new`.
        entered_rx.await.unwrap();
        rt.accounts
            .reset_acp_backend_if_same(&rt.sessions, "default", 1, &b1_for_reset)
            .await;
        let _ = release_tx.send(());

        turn_task.await.unwrap();

        let mut saw_retry = false;
        let mut saw_done = false;
        let mut saw_error = None;
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent { payload } = ev {
                match payload {
                    TurnStreamEvent::TurnProgress { phase, .. } if phase == "retrying" => {
                        saw_retry = true;
                    }
                    TurnStreamEvent::Done { stop_reason, .. } if stop_reason == "stop" => {
                        saw_done = true;
                    }
                    TurnStreamEvent::Error { message, .. } => {
                        saw_error = Some(message);
                    }
                    _ => {}
                }
            }
        }

        assert!(saw_retry, "expected TurnProgress retrying event");
        assert!(saw_done, "expected turn to succeed on replacement backend; err={saw_error:?}");
        assert!(saw_error.is_none(), "unexpected error: {saw_error:?}");
        assert_eq!(call_num.load(Ordering::SeqCst), 2);
        assert_eq!(b2_inner.session_counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn concurrent_turns_recover_transparently_when_acp_exits_unexpectedly_32099() {
        let spawns = Arc::new(AtomicUsize::new(0));
        let spawns_c = Arc::clone(&spawns);

        let connector: BackendConnector = Arc::new(move |_, _| {
            let n = spawns_c.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let backend: Arc<dyn AcpBackend> = if n == 0 {
                    ScriptedAccountBackend::new(ScriptedBehavior::PromptError(
                        "ACP RPC error on session/prompt (code -32099): agy acp process exited unexpectedly"
                            .into(),
                    ))
                } else {
                    ScriptedAccountBackend::new(ScriptedBehavior::OkReply("recovered".into()))
                };
                Ok(backend)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();

        let c_main = rt.register_turn("main-crash").await;
        let c_adv = rt.register_turn("advisor-crash").await;
        let h_main = tokio::spawn(
            Arc::clone(&rt).run_turn(simple_turn_req("main-crash", "s_main", "continue"), c_main),
        );
        let h_adv = tokio::spawn(
            Arc::clone(&rt)
                .run_turn(simple_turn_req("advisor-crash", "s_adv", "advise"), c_adv),
        );
        h_main.await.unwrap();
        h_adv.await.unwrap();

        let mut done_turns = Vec::new();
        let mut retrying_turns = Vec::new();
        let mut errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent { payload } = ev {
                match payload {
                    TurnStreamEvent::TurnProgress { turn_id, phase, .. }
                        if phase == "retrying" =>
                    {
                        retrying_turns.push(turn_id);
                    }
                    TurnStreamEvent::Done {
                        turn_id,
                        stop_reason,
                        ..
                    } if stop_reason == "stop" => done_turns.push(turn_id),
                    TurnStreamEvent::Error { message, .. } => errors.push(message),
                    _ => {}
                }
            }
        }

        assert!(errors.is_empty(), "expected zero errors, got: {errors:?}");
        assert_eq!(done_turns.len(), 2, "both main and advisor must complete");
        assert!(
            retrying_turns.len() >= 2,
            "both turns should report retrying progress: {retrying_turns:?}"
        );
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            2,
            "single-flight respawn should spawn only one replacement backend"
        );
    }

    #[tokio::test]
    async fn concurrent_session_new_recovers_when_sibling_failover_shuts_down_old_backend() {
        struct FailoverRaceBackend {
            init: InitializeResult,
            account: String,
            session_new_gate: Arc<tokio::sync::Notify>,
            release_session_new: Arc<tokio::sync::Notify>,
            first_session_created: std::sync::atomic::AtomicBool,
        }

        impl AcpBackend for FailoverRaceBackend {
            fn init_info(&self) -> &InitializeResult {
                &self.init
            }
            fn is_alive(&self) -> BoxFuture<'_, bool> {
                Box::pin(async { true })
            }
            fn shutdown(&self) -> BoxFuture<'_, ()> {
                let rel = Arc::clone(&self.release_session_new);
                Box::pin(async move {
                    rel.notify_waiters();
                })
            }
            fn session_new<'a>(
                &'a self,
                _cwd: &'a Path,
                _mcp_servers: Vec<McpHttpServer>,
                _system_prompt_append: Option<&'a str>,
            ) -> BoxFuture<'a, Result<SessionNewResult>> {
                Box::pin(async move {
                    if self.account == "default"
                        && self
                            .first_session_created
                            .swap(true, Ordering::SeqCst)
                    {
                        // Second concurrent turn arrives in `session_new` while first turn is
                        // triggering failover; shutdown wakes it with `-32000`.
                        self.session_new_gate.notify_one();
                        self.release_session_new.notified().await;
                        anyhow::bail!(
                            "ACP RPC error on session/new (code -32000): ACP connection shut down"
                        );
                    }
                    Ok(SessionNewResult {
                        session_id: format!("acp-{}", self.account),
                        models: None,
                        modes: None,
                        config_options: vec![],
                        meta: None,
                    })
                })
            }
            fn session_set_config_option<'a>(
                &'a self,
                _session_id: &'a str,
                _config_id: &'a str,
                _value: &'a str,
            ) -> BoxFuture<'a, Result<Vec<ConfigOption>>> {
                Box::pin(async { Ok(vec![]) })
            }
            fn start_prompt(&self, session_id: String, _prompt: Vec<Value>) -> PromptStream {
                let (utx, urx) = mpsc::unbounded_channel();
                let (dtx, drx) = oneshot::channel();
                let acct = self.account.clone();
                let gate = Arc::clone(&self.session_new_gate);
                tokio::spawn(async move {
                    if acct == "default" {
                        gate.notified().await;
                        let _ = dtx.send(Err(
                            "HTTP 429 RESOURCE_EXHAUSTED: quota exceeded".to_string()
                        ));
                    } else {
                        let _ = utx.send(SessionUpdateEvent::AgentMessageChunk {
                            session_id,
                            text: format!("from:{acct}"),
                        });
                        let _ = dtx.send(Ok(PromptResult {
                            stop_reason: "end_turn".to_string(),
                            usage: None,
                            meta: None,
                        }));
                    }
                });
                PromptStream::from_channels(urx, drx, None)
            }
            fn session_cancel(&self, _session_id: &str) -> Result<()> {
                Ok(())
            }
            fn session_close<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn authenticate<'a>(&'a self, _method_id: &'a str) -> BoxFuture<'a, Result<Value>> {
                Box::pin(async { Ok(json!({})) })
            }
            fn logout(&self) -> BoxFuture<'_, Result<Value>> {
                Box::pin(async { Ok(json!({})) })
            }
        }

        let mut cfg = PluginConfig::default();
        cfg.add_account("work").unwrap();
        let gate = Arc::new(tokio::sync::Notify::new());
        let rel = Arc::new(tokio::sync::Notify::new());
        let gate_c = Arc::clone(&gate);
        let rel_c = Arc::clone(&rel);

        let connector: BackendConnector = Arc::new(move |c, _| {
            let acct = c.active_account.clone();
            let g = Arc::clone(&gate_c);
            let r = Arc::clone(&rel_c);
            Box::pin(async move {
                Ok(Arc::new(FailoverRaceBackend {
                    init: InitializeResult {
                        protocol_version: 1,
                        agent_capabilities: json!({}),
                        agent_info: None,
                        auth_methods: vec![],
                    },
                    account: acct,
                    session_new_gate: g,
                    release_session_new: r,
                    first_session_created: std::sync::atomic::AtomicBool::new(false),
                }) as Arc<dyn AcpBackend>)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(cfg, tx, connector).await.unwrap();

        let c1 = rt.register_turn("fo-1").await;
        let c2 = rt.register_turn("fo-2").await;
        let h1 = tokio::spawn(Arc::clone(&rt).run_turn(simple_turn_req("fo-1", "s_fo1", "a"), c1));
        let h2 = tokio::spawn(Arc::clone(&rt).run_turn(simple_turn_req("fo-2", "s_fo2", "b"), c2));
        h1.await.unwrap();
        h2.await.unwrap();

        let mut replies = Vec::new();
        let mut errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent { payload } = ev {
                match payload {
                    TurnStreamEvent::TextDelta { delta, .. } => replies.push(delta),
                    TurnStreamEvent::Error { message, .. } => errors.push(message),
                    _ => {}
                }
            }
        }
        assert!(errors.is_empty(), "expected zero errors, got: {errors:?}");
        assert_eq!(replies, vec!["from:work", "from:work"]);
        assert_eq!(rt.config_snapshot().await.active_account, "work");
    }

    #[tokio::test]
    async fn sibling_stall_does_not_kill_shared_backend_for_healthy_concurrent_turn() {
        struct MixedStallBackend {
            init: InitializeResult,
            shutdown_calls: Arc<AtomicUsize>,
            session_counter: AtomicUsize,
            stalled_once: std::sync::atomic::AtomicBool,
            healthy_done: Arc<tokio::sync::Notify>,
        }

        impl AcpBackend for MixedStallBackend {
            fn init_info(&self) -> &InitializeResult {
                &self.init
            }
            fn is_alive(&self) -> BoxFuture<'_, bool> {
                Box::pin(async { true })
            }
            fn shutdown(&self) -> BoxFuture<'_, ()> {
                let sd = Arc::clone(&self.shutdown_calls);
                Box::pin(async move {
                    sd.fetch_add(1, Ordering::SeqCst);
                })
            }
            fn session_new<'a>(
                &'a self,
                _cwd: &'a Path,
                _mcp_servers: Vec<McpHttpServer>,
                _system_prompt_append: Option<&'a str>,
            ) -> BoxFuture<'a, Result<SessionNewResult>> {
                Box::pin(async move {
                    let n = self.session_counter.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(SessionNewResult {
                        session_id: format!("mixed-{n}"),
                        models: None,
                        modes: None,
                        config_options: vec![],
                        meta: None,
                    })
                })
            }
            fn session_set_config_option<'a>(
                &'a self,
                _session_id: &'a str,
                _config_id: &'a str,
                _value: &'a str,
            ) -> BoxFuture<'a, Result<Vec<ConfigOption>>> {
                Box::pin(async { Ok(vec![]) })
            }
            fn start_prompt(&self, session_id: String, prompt: Vec<Value>) -> PromptStream {
                let (utx, urx) = mpsc::unbounded_channel();
                let (dtx, drx) = oneshot::channel();
                let text = prompt
                    .first()
                    .and_then(|v| v.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let should_stall = text.contains("stall-me")
                    && !self.stalled_once.swap(true, Ordering::SeqCst);
                let healthy_done = Arc::clone(&self.healthy_done);
                let worker = tokio::spawn(async move {
                    if should_stall {
                        std::future::pending::<()>().await;
                    } else if text.contains("healthy") {
                        // Stream steadily across the sibling's stall window.
                        for chunk in ["part1-", "part2-", "part3"] {
                            let _ = utx.send(SessionUpdateEvent::AgentMessageChunk {
                                session_id: session_id.clone(),
                                text: chunk.to_string(),
                            });
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                        let _ = dtx.send(Ok(PromptResult {
                            stop_reason: "end_turn".to_string(),
                            usage: None,
                            meta: None,
                        }));
                        healthy_done.notify_waiters();
                    } else {
                        let _ = utx.send(SessionUpdateEvent::AgentMessageChunk {
                            session_id,
                            text: "subagent-recovered".to_string(),
                        });
                        let _ = dtx.send(Ok(PromptResult {
                            stop_reason: "end_turn".to_string(),
                            usage: None,
                            meta: None,
                        }));
                    }
                });
                PromptStream::from_channels(urx, drx, Some(worker))
            }
            fn session_cancel(&self, _session_id: &str) -> Result<()> {
                Ok(())
            }
            fn session_close<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn authenticate<'a>(&'a self, _method_id: &'a str) -> BoxFuture<'a, Result<Value>> {
                Box::pin(async { Ok(json!({})) })
            }
            fn logout(&self) -> BoxFuture<'_, Result<Value>> {
                Box::pin(async { Ok(json!({})) })
            }
        }

        let spawns = Arc::new(AtomicUsize::new(0));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let spawns_c = Arc::clone(&spawns);
        let shutdowns_c = Arc::clone(&shutdowns);
        let healthy_done = Arc::new(tokio::sync::Notify::new());
        let healthy_done_c = Arc::clone(&healthy_done);

        let connector: BackendConnector = Arc::new(move |_, _| {
            spawns_c.fetch_add(1, Ordering::SeqCst);
            let sd = Arc::clone(&shutdowns_c);
            let hd = Arc::clone(&healthy_done_c);
            Box::pin(async move {
                Ok(Arc::new(MixedStallBackend {
                    init: InitializeResult {
                        protocol_version: 1,
                        agent_capabilities: json!({}),
                        agent_info: None,
                        auth_methods: vec![],
                    },
                    shutdown_calls: sd,
                    session_counter: AtomicUsize::new(0),
                    stalled_once: std::sync::atomic::AtomicBool::new(false),
                    healthy_done: hd,
                }) as Arc<dyn AcpBackend>)
            })
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();
        rt.set_idle_stall_timeout_for_test(Some(Duration::from_millis(45)));

        let c_healthy = rt.register_turn("healthy-1").await;
        let c_stall = rt.register_turn("stall-sub").await;
        let h1 = tokio::spawn(
            Arc::clone(&rt)
                .run_turn(simple_turn_req("healthy-1", "s_h", "healthy"), c_healthy),
        );
        let h2 = tokio::spawn(
            Arc::clone(&rt)
                .run_turn(simple_turn_req("stall-sub", "s_sub", "stall-me"), c_stall),
        );
        h1.await.unwrap();
        h2.await.unwrap();

        let mut healthy_text = String::new();
        let mut sub_text = String::new();
        let mut errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent { payload } = ev {
                match payload {
                    TurnStreamEvent::TextDelta { turn_id, delta } => {
                        if turn_id == "healthy-1" {
                            healthy_text.push_str(&delta);
                        } else {
                            sub_text.push_str(&delta);
                        }
                    }
                    TurnStreamEvent::Error { message, .. } => errors.push(message),
                    _ => {}
                }
            }
        }

        assert!(errors.is_empty(), "expected zero errors, got: {errors:?}");
        assert_eq!(healthy_text, "part1-part2-part3");
        assert_eq!(sub_text, "subagent-recovered");
        assert_eq!(
            shutdowns.load(Ordering::SeqCst),
            0,
            "single stalled subagent must not nuke shared backend while healthy sibling is active"
        );
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn crash_loop_stops_after_bounded_retries_and_mid_text_crash_cleans_up() {
        // Case 1: Persistent crash loop stops after 2 retries (3 total attempts) and reports -32099.
        let spawns = Arc::new(AtomicUsize::new(0));
        let spawns_c = Arc::clone(&spawns);
        let connector: BackendConnector = Arc::new(move |_, _| {
            spawns_c.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(ScriptedAccountBackend::new(ScriptedBehavior::PromptError(
                    "ACP RPC error on session/prompt (code -32099): agy acp process exited unexpectedly"
                        .into(),
                )) as Arc<dyn AcpBackend>)
            })
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let rt = Runtime::with_connector(PluginConfig::default(), tx, connector)
            .await
            .unwrap();
        let c1 = rt.register_turn("loop-1").await;
        Arc::clone(&rt)
            .run_turn(simple_turn_req("loop-1", "s_loop", "hi"), c1)
            .await;

        let mut errs = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::Error { message, .. },
            } = ev
            {
                errs.push(message);
            }
        }
        assert_eq!(spawns.load(Ordering::SeqCst), 3, "1 initial + 2 retries");
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("-32099"), "got: {}", errs[0]);

        // Case 2: Crash AFTER visible text does not duplicate output, resets dead backend,
        // and the next turn succeeds on a fresh backend.
        let spawns2 = Arc::new(AtomicUsize::new(0));
        let spawns2_c = Arc::clone(&spawns2);
        let connector2: BackendConnector = Arc::new(move |_, _| {
            let n = spawns2_c.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let backend: Arc<dyn AcpBackend> = if n == 0 {
                    ScriptedAccountBackend::new(ScriptedBehavior::MidStreamError {
                        partial: "partial ".into(),
                        error: "ACP RPC error on session/prompt (code -32099): agy acp process exited unexpectedly"
                            .into(),
                    })
                } else {
                    ScriptedAccountBackend::new(ScriptedBehavior::OkReply("next-turn-ok".into()))
                };
                Ok(backend)
            })
        });
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let rt2 = Runtime::with_connector(PluginConfig::default(), tx2, connector2)
            .await
            .unwrap();
        let c2 = rt2.register_turn("mid-crash").await;
        Arc::clone(&rt2)
            .run_turn(simple_turn_req("mid-crash", "s_mc", "first"), c2)
            .await;

        let mut text1 = String::new();
        let mut err1 = None;
        while let Ok(ev) = rx2.try_recv() {
            if let OutboundEvent::TurnEvent { payload } = ev {
                match payload {
                    TurnStreamEvent::TextDelta { delta, .. } => text1.push_str(&delta),
                    TurnStreamEvent::Error { message, .. } => err1 = Some(message),
                    _ => {}
                }
            }
        }
        assert_eq!(text1, "partial ");
        assert!(err1.as_deref().unwrap_or("").contains("-32099"));
        assert!(
            !rt2.accounts.has_active_backend().await,
            "dead backend must be cleared even after mid-stream crash"
        );

        let c3 = rt2.register_turn("after-crash").await;
        Arc::clone(&rt2)
            .run_turn(simple_turn_req("after-crash", "s_mc", "retry"), c3)
            .await;
        let mut text2 = String::new();
        while let Ok(ev) = rx2.try_recv() {
            if let OutboundEvent::TurnEvent {
                payload: TurnStreamEvent::TextDelta { delta, .. },
            } = ev
            {
                text2.push_str(&delta);
            }
        }
        assert_eq!(text2, "next-turn-ok");
        assert_eq!(spawns2.load(Ordering::SeqCst), 2);
    }
}
