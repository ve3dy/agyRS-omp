use crate::accounts::{
    AccountHealthTracker, FailoverReason, account_root_dir, accounts_root_dir,
    classify_failover_error, derive_account_id_from_email, ensure_account_home_dir,
    probe_account_status, probe_account_usage, run_browser_oauth_login,
    run_browser_oauth_login_in_home, run_cli_logout, sweep_stale_pending_account_dirs,
    validate_account_id,
};
use crate::acp::client::{AcpBackend, PermissionHandler, PromptStream, StdioAcpBackend, discover_models};
use crate::acp::protocol::{AcpUsage, McpHttpServer, PermissionOutcome, SessionUpdateEvent};
use crate::config::{
    DiscoveredModel, ModelsCache, PermissionMode, PluginConfig, ToolMode, default_fallback_models,
    move_staged_account_dir, purge_isolated_account_tokens, remove_dir_all_resilient,
    resolve_effort, to_omp_model_json,
};
use crate::mcp::bridge::{
    EmittedToolCall, OmpToolDef, SessionBridge, fingerprint_tools, omp_tool_result_to_mcp,
};
use crate::mcp::server::LoopbackMcpServer;
use crate::permissions::{OMP_MCP_SERVER_NAME, PermissionDecision, PermissionPolicy};
use crate::sync::{
    ConversationSync, UsageTracker, build_system_prompt_append, extract_system_prompt_text,
    hash_str, sanitize_system_prompt_for_agy,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock, mpsc, oneshot, watch};
use tracing::{debug, info, warn};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnRequest {
    pub turn_id: String,
    pub session_id: String,
    pub model_id: String,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub disable_reasoning: bool,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<Value>,
    /// When true, reuse the last cached system prompt for `session_id` (JS IPC delta optimization).
    #[serde(default)]
    pub use_cached_system_prompt: bool,
    #[serde(default)]
    pub tools: Option<Vec<OmpToolDef>>,
    /// When true, reuse the last cached tools for `session_id` (JS IPC delta optimization).
    #[serde(default)]
    pub use_cached_tools: bool,
    #[serde(default)]
    pub tool_choice: Option<Value>,
    /// When true (e.g. one-shot OMP subagent/title/compaction without explicit sessionId),
    /// close the ACP session immediately after the turn completes.
    #[serde(default)]
    pub ephemeral: bool,
    #[serde(default)]
    pub messages: Vec<Value>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnStreamEvent {
    ThinkingDelta {
        turn_id: String,
        delta: String,
    },
    TextDelta {
        turn_id: String,
        delta: String,
    },
    ToolCall {
        turn_id: String,
        id: String,
        name: String,
        arguments: Value,
    },
    Usage {
        turn_id: String,
        usage: AcpUsage,
    },
    Done {
        turn_id: String,
        stop_reason: String,
        usage: AcpUsage,
    },
    Error {
        turn_id: String,
        message: String,
        aborted: bool,
    },
}

/// Typed outbound IPC events emitted from `Runtime` to the Node plugin host.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum OutboundEvent {
    TurnEvent {
        payload: TurnStreamEvent,
    },
    PermissionRequest {
        #[serde(rename = "permissionId")]
        permission_id: String,
        title: String,
        #[serde(rename = "toolName")]
        tool_name: String,
        summary: String,
    },
    AccountSwitched {
        from: String,
        to: String,
        reason: String,
        automatic: bool,
        #[serde(rename = "cooldownSecs", skip_serializing_if = "Option::is_none")]
        cooldown_secs: Option<u64>,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigPatch {
    pub tool_mode: Option<String>,
    pub permission_mode: Option<String>,
    pub image_model: Option<String>,
    pub batch_coalesce_ms: Option<u64>,
    pub tool_call_timeout_secs: Option<u64>,
    pub isolate_gemini_dir: Option<bool>,
    pub auto_failover: Option<bool>,
    pub failover_cooldown_secs: Option<u64>,
}

pub struct HostPermissionBroker {
    outbound_tx: mpsc::UnboundedSender<OutboundEvent>,
    pending: Mutex<HashMap<String, oneshot::Sender<bool>>>,
}

impl HostPermissionBroker {
    pub fn new(outbound_tx: mpsc::UnboundedSender<OutboundEvent>) -> Arc<Self> {
        Arc::new(Self {
            outbound_tx,
            pending: Mutex::new(HashMap::new()),
        })
    }

    pub async fn ask(&self, title: String, tool_name: String, summary: String) -> bool {
        let permission_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(permission_id.clone(), tx);

        let ev = OutboundEvent::PermissionRequest {
            permission_id: permission_id.clone(),
            title,
            tool_name,
            summary,
        };
        if self.outbound_tx.send(ev).is_err() {
            self.pending.lock().await.remove(&permission_id);
            return false;
        }

        match tokio::time::timeout(Duration::from_secs(300), rx).await {
            Ok(Ok(allowed)) => allowed,
            _ => {
                self.pending.lock().await.remove(&permission_id);
                false
            }
        }
    }

    pub async fn reply(&self, permission_id: &str, allowed: bool) {
        if let Some(tx) = self.pending.lock().await.remove(permission_id) {
            let _ = tx.send(allowed);
        }
    }

    pub async fn cancel_all(&self) {
        let mut map = self.pending.lock().await;
        for (_, tx) in map.drain() {
            let _ = tx.send(false);
        }
    }
}

struct InFlightPrompt {
    stream: PromptStream,
    usage: UsageTracker,
}

struct ActiveBackend {
    account_id: String,
    backend: Arc<dyn AcpBackend>,
}

struct ManagedSession {
    account_id: String,
    acp_session_id: String,
    cwd: PathBuf,
    bridge: Option<Arc<SessionBridge>>,
    cached_tools: Vec<OmpToolDef>,
    cached_system_prompt: Option<String>,
    tool_fingerprint: u64,
    system_prompt_hash: u64,
    tool_mode: ToolMode,
    current_model: Option<String>,
    current_effort: Option<String>,
    sync: ConversationSync,
    in_flight: Option<InFlightPrompt>,
    cancelling_prompt: Option<PromptStream>,
}

type BackendConnector = Arc<
    dyn Fn(
            PluginConfig,
            PermissionHandler,
        ) -> crate::acp::client::BoxFuture<'static, Result<Arc<dyn AcpBackend>>>
        + Send
        + Sync,
>;

type SessionDeltaCache = HashMap<String, (Vec<OmpToolDef>, Option<String>)>;

pub struct Runtime {
    config: Arc<RwLock<PluginConfig>>,
    acp: Mutex<Option<ActiveBackend>>,
    backend_warmed: AtomicBool,
    connector: BackendConnector,
    mcp_server: Arc<LoopbackMcpServer>,
    sessions: Mutex<HashMap<String, Arc<Mutex<ManagedSession>>>>,
    session_delta_cache: Mutex<SessionDeltaCache>,
    active_turns: Mutex<HashMap<String, watch::Sender<bool>>>,
    models_cache: RwLock<Vec<DiscoveredModel>>,
    account_health: Mutex<AccountHealthTracker>,
    account_op_lock: Mutex<()>,
    persist_config: bool,
    use_cli_oauth_login: bool,
    permission_broker: Arc<HostPermissionBroker>,
    outbound_tx: mpsc::UnboundedSender<OutboundEvent>,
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
        mut config: PluginConfig,
        outbound_tx: mpsc::UnboundedSender<OutboundEvent>,
        connector: BackendConnector,
        persist_config: bool,
        use_cli_oauth_login: bool,
    ) -> Result<Arc<Self>> {
        config.normalize_accounts();
        if persist_config {
            sweep_stale_pending_account_dirs();
        }
        let mcp_server = Arc::new(LoopbackMcpServer::start(config.tool_call_timeout_secs).await?);
        let initial_models = ModelsCache::load()
            .map(|c| c.models)
            .filter(|m| !m.is_empty())
            .unwrap_or_else(default_fallback_models);
        let permission_broker = HostPermissionBroker::new(outbound_tx.clone());

        Ok(Arc::new(Self {
            config: Arc::new(RwLock::new(config)),
            acp: Mutex::new(None),
            backend_warmed: AtomicBool::new(false),
            connector,
            mcp_server,
            sessions: Mutex::new(HashMap::new()),
            session_delta_cache: Mutex::new(HashMap::new()),
            active_turns: Mutex::new(HashMap::new()),
            models_cache: RwLock::new(initial_models),
            account_health: Mutex::new(AccountHealthTracker::default()),
            account_op_lock: Mutex::new(()),
            persist_config,
            use_cli_oauth_login,
            permission_broker,
            outbound_tx,
        }))
    }

    async fn mutate_config<T, F>(&self, mutate: F) -> Result<T>
    where
        F: FnOnce(&mut PluginConfig) -> Result<T>,
    {
        let mut cfg = self.config.write().await;
        if self.persist_config {
            cfg.update_on_disk(mutate)
        } else {
            mutate(&mut cfg)
        }
    }

    pub async fn config_snapshot(&self) -> PluginConfig {
        self.config.read().await.clone()
    }

    pub async fn update_config(&self, patch: ConfigPatch) -> Result<PluginConfig> {
        let (updated, restart_acp, new_timeout) = self
            .mutate_config(|cfg| {
                let mut restart_acp = false;
                let mut new_timeout = None;
                if let Some(tm) = &patch.tool_mode {
                    let parsed = ToolMode::from_str(tm)?;
                    if parsed != cfg.tool_mode {
                        cfg.tool_mode = parsed;
                        restart_acp = true;
                    }
                }
                if let Some(pm) = &patch.permission_mode {
                    let parsed = PermissionMode::from_str(pm)?;
                    if parsed != cfg.permission_mode {
                        cfg.permission_mode = parsed;
                        if cfg.tool_mode == ToolMode::NativeAcp {
                            restart_acp = true;
                        }
                    }
                }
                if let Some(im) = &patch.image_model
                    && !im.trim().is_empty()
                {
                    cfg.image_model = im.trim().to_string();
                }
                if let Some(ms) = patch.batch_coalesce_ms {
                    cfg.batch_coalesce_ms = ms.clamp(5, 500);
                }
                if let Some(secs) = patch.tool_call_timeout_secs {
                    cfg.tool_call_timeout_secs = secs.max(10);
                    new_timeout = Some(cfg.tool_call_timeout_secs);
                }
                if let Some(iso) = patch.isolate_gemini_dir
                    && iso != cfg.isolate_gemini_dir
                {
                    cfg.isolate_gemini_dir = iso;
                    restart_acp = true;
                }
                if let Some(af) = patch.auto_failover {
                    cfg.auto_failover = af;
                }
                if let Some(secs) = patch.failover_cooldown_secs {
                    cfg.failover_cooldown_secs = secs.clamp(15, 3600);
                }
                Ok((cfg.clone(), restart_acp, new_timeout))
            })
            .await?;

        if let Some(secs) = new_timeout {
            self.mcp_server.set_tool_timeout_secs(secs);
        }
        if restart_acp {
            // Switching tool_mode or isolation profile requires respawning `agy acp` with the new
            // `--gemini-dir` PreToolUse hook profile and resetting sessions cleanly.
            self.reset_acp_backend().await;
        }
        Ok(updated)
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
        self.permission_broker.reply(permission_id, allowed).await;
    }

    async fn persist_account_tier_if_changed(&self, account_id: &str, tier: String) {
        let needs_update = {
            let cfg = self.config.read().await;
            cfg.find_account(account_id)
                .is_some_and(|a| a.tier_name.as_deref() != Some(tier.as_str()))
        };
        if needs_update {
            let acct = account_id.to_string();
            let _ = self
                .mutate_config(|cfg| {
                    cfg.update_account_metadata(&acct, None, Some(tier));
                    Ok(())
                })
                .await;
        }
    }

    /// Pre-connect the ACP process AND boot its Go language server + OAuth + model catalog
    /// in the background so the user's first prompt skips the ~1s cold start completely.
    pub async fn warmup(&self, cwd: &Path) -> Result<()> {
        let (account_id, backend) = self.ensure_acp_with_account().await?;
        if self
            .backend_warmed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            match discover_models(backend.as_ref(), cwd).await {
                Ok(cache) => {
                    if !cache.models.is_empty() {
                        let _ = cache.save();
                        *self.models_cache.write().await = cache.models;
                    }
                    if let Some(tier) = cache.tier_name {
                        self.persist_account_tier_if_changed(&account_id, tier).await;
                    }
                }
                Err(err) => {
                    self.backend_warmed.store(false, Ordering::SeqCst);
                    debug!("background ACP warmup probe failed: {err:#}");
                }
            }
        }
        Ok(())
    }

    pub async fn ensure_acp_with_account(&self) -> Result<(String, Arc<dyn AcpBackend>)> {
        for _attempt in 0..3 {
            let cfg_snapshot = self.config.read().await.clone();
            let desired_account = cfg_snapshot.active_account.clone();

            let mut guard = self.acp.lock().await;
            let mut reconnected = false;
            let mut stale_backend: Option<Arc<dyn AcpBackend>> = None;

            if let Some(active) = guard.as_ref() {
                if active.account_id == desired_account && active.backend.is_alive().await {
                    return Ok((active.account_id.clone(), Arc::clone(&active.backend)));
                }
                if active.account_id != desired_account {
                    info!(
                        from = %active.account_id,
                        to = %desired_account,
                        "active account changed; respawning agy acp backend"
                    );
                    stale_backend = guard.take().map(|a| a.backend);
                } else {
                    warn!("existing agy acp process is no longer alive; reconnecting");
                    stale_backend = guard.take().map(|a| a.backend);
                }
                reconnected = true;
            }

            let cfg_arc = Arc::clone(&self.config);
            let broker = Arc::clone(&self.permission_broker);

            let perm_handler: PermissionHandler = Arc::new(move |params| {
                let cfg_arc = Arc::clone(&cfg_arc);
                let broker = Arc::clone(&broker);
                Box::pin(async move {
                    let policy = {
                        let c = cfg_arc.read().await;
                        PermissionPolicy::from_modes(c.tool_mode, c.permission_mode)
                    };
                    match policy.evaluate(&params) {
                        PermissionDecision::Allow(opt_id) | PermissionDecision::Deny(opt_id) => {
                            PermissionOutcome::Selected(opt_id)
                        }
                        PermissionDecision::AskHost {
                            title,
                            tool_name,
                            summary,
                            allow_option_id,
                            deny_option_id,
                        } => {
                            let allowed = broker.ask(title, tool_name, summary).await;
                            if allowed {
                                PermissionOutcome::Selected(allow_option_id)
                            } else if !deny_option_id.is_empty() {
                                PermissionOutcome::Selected(deny_option_id)
                            } else {
                                PermissionOutcome::Cancelled
                            }
                        }
                    }
                })
            });

            let backend = (self.connector)(cfg_snapshot, perm_handler).await?;

            // Re-verify `active_account` after spawning (TOCTOU guard): if another task switched
            // or removed the account while we were connecting, shut down this stale backend
            // instead of caching it, and retry for the new active account.
            let current_active = self.config.read().await.active_account.clone();
            if current_active != desired_account {
                drop(guard);
                backend.shutdown().await;
                if let Some(old) = stale_backend {
                    old.shutdown().await;
                }
                if reconnected {
                    self.clear_stale_sessions().await;
                }
                continue;
            }

            *guard = Some(ActiveBackend {
                account_id: desired_account.clone(),
                backend: Arc::clone(&backend),
            });
            self.backend_warmed.store(false, Ordering::SeqCst);
            drop(guard);

            if let Some(old) = stale_backend {
                old.shutdown().await;
            }
            if reconnected {
                // Clear stale ACP session IDs from the dead/old process so the next turn starts cleanly.
                self.clear_stale_sessions().await;
            }
            return Ok((desired_account, backend));
        }

        anyhow::bail!("Active account changed repeatedly while connecting ACP backend")
    }

    async fn clear_stale_sessions(&self) {
        let drained: Vec<Arc<Mutex<ManagedSession>>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for s_arc in drained {
            let mut sess = s_arc.lock().await;
            if let Some(bridge) = &sess.bridge {
                self.mcp_server.unregister(&bridge.bridge_id).await;
            }
            sess.in_flight.take();
            sess.cancelling_prompt.take();
        }
    }

    async fn reset_acp_backend(&self) {
        self.reset_acp_backend_with_cancel(true).await;
    }

    async fn reset_acp_backend_for_failover(&self) {
        self.reset_acp_backend_with_cancel(false).await;
    }

    async fn reset_acp_backend_with_cancel(&self, cancel_turns: bool) {
        if cancel_turns {
            self.cancel_all_turns().await;
            self.permission_broker.cancel_all().await;
        }
        let drained: Vec<Arc<Mutex<ManagedSession>>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        let old_backend = self.acp.lock().await.take().map(|a| a.backend);
        self.backend_warmed.store(false, Ordering::SeqCst);

        // During auto-failover (`cancel_turns == false`), shut down the old backend FIRST so any
        // concurrent turn holding a `ManagedSession` lock on `old_backend` wakes up immediately
        // instead of blocking failover cleanup.
        if !cancel_turns
            && let Some(acp) = &old_backend
        {
            acp.shutdown().await;
        }

        for s_arc in drained {
            let mut sess = s_arc.lock().await;
            if let Some(bridge) = &sess.bridge {
                self.mcp_server.unregister(&bridge.bridge_id).await;
            }
            sess.in_flight.take();
            sess.cancelling_prompt.take();
            if cancel_turns
                && let Some(acp) = &old_backend
            {
                let _ = acp.session_cancel(&sess.acp_session_id);
                let _ = acp.session_close(&sess.acp_session_id).await;
            }
        }

        if cancel_turns
            && let Some(acp) = old_backend
        {
            acp.shutdown().await;
        }
    }

    async fn refresh_models_with_backend(
        &self,
        cwd: &Path,
    ) -> Result<(Arc<dyn AcpBackend>, ModelsCache)> {
        let (account_id, backend) = self.ensure_acp_with_account().await?;
        let cache = discover_models(backend.as_ref(), cwd).await?;
        if !cache.models.is_empty() {
            let _ = cache.save();
            *self.models_cache.write().await = cache.models.clone();
        }
        if let Some(tier) = &cache.tier_name {
            self.persist_account_tier_if_changed(&account_id, tier.clone())
                .await;
        }
        Ok((backend, cache))
    }

    pub async fn refresh_models(&self, cwd: &Path) -> Result<ModelsCache> {
        let (_, cache) = self.refresh_models_with_backend(cwd).await?;
        Ok(cache)
    }

    pub async fn doctor_report(&self, cwd: &Path) -> Result<Value> {
        let acp_res = self.refresh_models_with_backend(cwd).await;

        // Opportunistically refresh active account email via `agy login --status`,
        // clearing stale metadata if the account is no longer signed in.
        {
            let (agy_bin_opt, active_acct) = {
                let cfg = self.config.read().await;
                (cfg.resolve_agy_bin().ok(), cfg.active_account_profile())
            };
            if let Some(bin) = agy_bin_opt
                && let Ok(probe) = probe_account_status(&bin, &active_acct).await
            {
                if probe.signed_in && probe.email.is_some() {
                    if active_acct.email != probe.email {
                        let acct_id = active_acct.id.clone();
                        let email = probe.email;
                        let _ = self
                            .mutate_config(|cfg| {
                                cfg.update_account_metadata(&acct_id, email, None);
                                Ok(())
                            })
                            .await;
                    }
                } else if !probe.signed_in
                    && (active_acct.email.is_some() || active_acct.tier_name.is_some())
                {
                    let acct_id = active_acct.id.clone();
                    let _ = self
                        .mutate_config(|cfg| {
                            cfg.clear_account_metadata(&acct_id);
                            Ok(())
                        })
                        .await;
                }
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
                let active_acct = cfg.active_account_profile();
                Ok(json!({
                    "ok": false,
                    "error": format!("{err:#}"),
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
                    "activeSessions": active_sessions,
                    "config": &cfg,
                }))
            }
        }
    }

    /// List all configured accounts with optional live auth & quota probes plus runtime cooldown health.
    pub async fn list_accounts(&self, probe_auth: bool, probe_usage: bool) -> Result<Value> {
        let cfg_snap = self.config_snapshot().await;
        let agy_bin = cfg_snap.resolve_agy_bin().ok();
        let now = Instant::now();

        let mut auth_probes: HashMap<String, crate::accounts::AccountAuthProbe> = HashMap::new();
        if probe_auth && let Some(bin) = &agy_bin {
            let mut set = tokio::task::JoinSet::new();
            for acct in cfg_snap.accounts.clone() {
                let bin = bin.clone();
                set.spawn(async move {
                    let res = probe_account_status(&bin, &acct).await;
                    (acct.id, res)
                });
            }
            while let Some(joined) = set.join_next().await {
                if let Ok((id, Ok(probe))) = joined {
                    auth_probes.insert(id, probe);
                }
            }
            // Persist any newly discovered emails or cleared sign-out state via `mutate_config`
            // so concurrent on-disk edits are preserved.
            if !auth_probes.is_empty() {
                let needs_update = {
                    let cfg = self.config.read().await;
                    auth_probes.iter().any(|(id, probe)| {
                        cfg.find_account(id).is_some_and(|a| {
                            if probe.signed_in && probe.email.is_some() {
                                a.email != probe.email
                            } else if !probe.signed_in {
                                a.email.is_some() || a.tier_name.is_some()
                            } else {
                                false
                            }
                        })
                    })
                };
                if needs_update {
                    let _ = self
                        .mutate_config(|cfg| {
                            for (id, probe) in &auth_probes {
                                if probe.signed_in && probe.email.is_some() {
                                    cfg.update_account_metadata(id, probe.email.clone(), None);
                                } else if !probe.signed_in {
                                    cfg.clear_account_metadata(id);
                                }
                            }
                            Ok(())
                        })
                        .await;
                }
            }
        }

        let mut usage_map: HashMap<String, Result<Vec<crate::accounts::QuotaEntry>, String>> =
            HashMap::new();
        if probe_usage && let Some(bin) = &agy_bin {
            let mut set = tokio::task::JoinSet::new();
            for acct in cfg_snap.accounts.clone() {
                if let Some(p) = auth_probes.get(&acct.id)
                    && !p.signed_in
                {
                    continue;
                }
                let bin = bin.clone();
                set.spawn(async move {
                    let res = probe_account_usage(&bin, &acct)
                        .await
                        .map_err(|e| format!("{e:#}"));
                    (acct.id, res)
                });
            }
            while let Some(joined) = set.join_next().await {
                if let Ok((id, res)) = joined {
                    usage_map.insert(id, res);
                }
            }
        }

        let cfg_latest = self.config_snapshot().await;
        let health = self.account_health.lock().await;
        let mut items = Vec::with_capacity(cfg_latest.accounts.len());
        for acct in &cfg_latest.accounts {
            let probe = auth_probes.get(&acct.id);
            let h = health.snapshot(&acct.id, now);
            let mut row = json!({
                "id": acct.id,
                "active": acct.id == cfg_latest.active_account,
                "isolatedHome": acct.isolated_home,
                "disabled": acct.disabled,
                "email": probe.and_then(|p| p.email.clone()).or_else(|| acct.email.clone()),
                "tierName": acct.tier_name,
                "signedIn": probe.map(|p| p.signed_in),
                "authMethod": probe.and_then(|p| p.method.clone()),
                "health": h,
            });
            if let Some(usage_res) = usage_map.get(&acct.id) {
                match usage_res {
                    Ok(entries) => row["usage"] = serde_json::to_value(entries)?,
                    Err(err) => row["usageError"] = json!(err),
                }
            }
            items.push(row);
        }

        Ok(json!({
            "activeAccount": cfg_latest.active_account,
            "autoFailover": cfg_latest.auto_failover,
            "failoverCooldownSecs": cfg_latest.failover_cooldown_secs,
            "accounts": items,
        }))
    }

    pub async fn add_account(
        &self,
        raw_id: Option<&str>,
        login_method: Option<&str>,
    ) -> Result<Value> {
        let explicit_id = raw_id.map(str::trim).filter(|s| !s.is_empty());

        // Fast, atomic CLI OAuth path for `oauth-personal`: authenticate in an isolated staging home
        // dir BEFORE registering the account in config.json so:
        // 1. A cancelled/failed login NEVER leaves an empty account slot or disrupts `active_account`.
        // 2. When no explicit name is given, the account is automatically named after the signed-in
        //    email's username (e.g. `example@gmail.com` -> `example`).
        if let Some(method) = login_method
            && self.use_cli_oauth_login
            && method == "oauth-personal"
        {
            let validated_explicit = match explicit_id {
                Some(id) => Some(validate_account_id(id)?),
                None => None,
            };
            let agy_bin = {
                let cfg = self.config.read().await;
                if let Some(ref id) = validated_explicit
                    && cfg.accounts.iter().any(|a| a.id == *id)
                {
                    anyhow::bail!("Account '{id}' already exists");
                }
                cfg.resolve_agy_bin()?
            };

            let staging_root = accounts_root_dir()
                .join(format!(".pending-{}", Uuid::new_v4().simple()));
            let staging_home = staging_root.join("home");

            let probe = match run_browser_oauth_login_in_home(&agy_bin, &staging_home).await {
                Ok(p) => p,
                Err(err) => {
                    let _ = remove_dir_all_resilient(&staging_root);
                    return Err(err);
                }
            };

            let (profile, prev_active) = {
                let _op_guard = self.account_op_lock.lock().await;
                let mut cfg = self.config.write().await;
                let apply_add = |target_cfg: &mut PluginConfig| -> Result<(crate::accounts::AccountProfile, String)> {
                    let existing_ids: HashSet<String> =
                        target_cfg.accounts.iter().map(|a| a.id.clone()).collect();
                    let final_id = match validated_explicit.as_ref() {
                        Some(id) => {
                            // Re-check duplicates under the write lock BEFORE touching final_root
                            // on disk so a concurrent add can never overwrite an existing account.
                            if existing_ids.contains(id) {
                                anyhow::bail!("Account '{id}' already exists");
                            }
                            id.clone()
                        }
                        None => derive_account_id_from_email(probe.email.as_deref(), &existing_ids),
                    };

                    let prev = target_cfg.active_account.clone();
                    let mut profile = target_cfg.add_account(&final_id)?;
                    if probe.email.is_some() {
                        target_cfg.update_account_metadata(&profile.id, probe.email.clone(), None);
                        profile.email = probe.email.clone();
                    }
                    target_cfg.set_active_account(&profile.id)?;

                    if self.persist_config {
                        let final_root = account_root_dir(&final_id);
                        // Safe to clean stale unowned directory only after confirming `final_id`
                        // is NOT registered in `accounts`.
                        move_staged_account_dir(
                            &staging_root,
                            &final_root,
                            target_cfg.app_data_dir.as_deref(),
                        )?;
                    } else {
                        let _ = remove_dir_all_resilient(&staging_root);
                    }
                    Ok((profile, prev))
                };

                let res = if self.persist_config {
                    cfg.update_on_disk(apply_add)
                } else {
                    apply_add(&mut cfg)
                };
                match res {
                    Ok(pair) => pair,
                    Err(err) => {
                        let _ = remove_dir_all_resilient(&staging_root);
                        return Err(err);
                    }
                }
            };

            self.account_health.lock().await.clear(&profile.id);
            self.reset_acp_backend().await;
            if prev_active != profile.id {
                self.emit_account_switched(
                    &prev_active,
                    &profile.id,
                    "added and switched",
                    false,
                    None,
                );
            }

            return Ok(json!({
                "added": true,
                "account": profile.id,
                "activeAccount": profile.id,
                "email": profile.email,
                "signedIn": probe.signed_in,
                "method": method,
            }));
        }

        let _op_guard = self.account_op_lock.lock().await;
        let (profile, prev_active) = self
            .mutate_config(|cfg| {
                let prev = cfg.active_account.clone();
                let chosen_id = match explicit_id {
                    Some(id) => id.to_string(),
                    None => {
                        let existing_ids: HashSet<String> =
                            cfg.accounts.iter().map(|a| a.id.clone()).collect();
                        derive_account_id_from_email(None, &existing_ids)
                    }
                };
                let profile = cfg.add_account(&chosen_id)?;
                if self.persist_config {
                    let root = account_root_dir(&profile.id);
                    if root.exists() {
                        remove_dir_all_resilient(&root).with_context(|| {
                            format!(
                                "failed to clear leftover directory {} before creating new account",
                                root.display()
                            )
                        })?;
                    }
                    ensure_account_home_dir(&profile.id)?;
                }
                if login_method.is_some() {
                    cfg.set_active_account(&profile.id)?;
                }
                Ok((profile, prev))
            })
            .await?;

        if let Some(method) = login_method {
            if prev_active != profile.id {
                self.reset_acp_backend().await;
                self.emit_account_switched(
                    &prev_active,
                    &profile.id,
                    "added and switched",
                    false,
                    None,
                );
            }
            let auth_res = match self.login_account_locked(Some(&profile.id), method).await {
                Ok(res) => res,
                Err(err) => {
                    // Roll back completely: remove the unauthenticated profile, restore active_account,
                    // and delete its isolated directory so failed logins never leave empty slots.
                    let _ = self
                        .mutate_config(|cfg| {
                            let _ = cfg.remove_account(&profile.id);
                            if prev_active != profile.id {
                                let _ = cfg.set_active_account(&prev_active);
                            }
                            Ok(())
                        })
                        .await;
                    self.account_health.lock().await.clear(&profile.id);
                    // Shut down ACP BEFORE removing the isolated directory so no running process
                    // holds open handles inside `dir`.
                    self.reset_acp_backend().await;
                    if self.persist_config && profile.isolated_home {
                        let dir = account_root_dir(&profile.id);
                        if dir.exists() {
                            let _ = remove_dir_all_resilient(&dir);
                        }
                    }
                    if prev_active != profile.id {
                        self.emit_account_switched(
                            &profile.id,
                            &prev_active,
                            "login failed; reverted",
                            false,
                            None,
                        );
                    }
                    return Err(err);
                }
            };
            return Ok(json!({
                "added": true,
                "account": profile.id,
                "activeAccount": profile.id,
                "email": auth_res.get("email").cloned().unwrap_or(Value::Null),
                "signedIn": auth_res.get("signedIn").cloned().unwrap_or(Value::Bool(true)),
                "method": method,
            }));
        }

        Ok(json!({
            "added": true,
            "account": profile.id,
            "activeAccount": prev_active,
            "isolatedHome": profile.isolated_home,
        }))
    }

    pub async fn switch_account(&self, raw_id: &str) -> Result<Value> {
        let _op_guard = self.account_op_lock.lock().await;
        self.switch_account_locked(raw_id).await
    }

    async fn switch_account_locked(&self, raw_id: &str) -> Result<Value> {
        let (from, target) = self
            .mutate_config(|cfg| {
                let prev = cfg.active_account.clone();
                let target = cfg.set_active_account(raw_id)?;
                Ok((prev, target))
            })
            .await?;

        self.account_health.lock().await.clear(&target.id);
        let changed = from != target.id;
        if changed {
            self.reset_acp_backend().await;
            self.emit_account_switched(&from, &target.id, "manual switch", false, None);
        }

        Ok(json!({
            "switched": changed,
            "from": from,
            "activeAccount": target.id,
            "email": target.email,
            "tierName": target.tier_name,
        }))
    }

    pub async fn remove_account(&self, raw_id: &str) -> Result<Value> {
        let _op_guard = self.account_op_lock.lock().await;
        let norm = validate_account_id(raw_id)?;
        if norm == crate::accounts::DEFAULT_ACCOUNT_ID {
            anyhow::bail!(
                "Cannot remove the built-in '{}' account. You can disable it instead.",
                crate::accounts::DEFAULT_ACCOUNT_ID
            );
        }

        // Update config FIRST (removing the account and switching `active_account` away to a
        // fallback if it was active) so no concurrent turn can respawn `agy acp` inside the
        // directory we are about to log out and delete.
        let (removed, prev_active, new_active, cfg_snap) = self
            .mutate_config(|cfg| {
                let prev = cfg.active_account.clone();
                let removed = cfg.remove_account(&norm)?;
                let next = cfg.active_account.clone();
                Ok((removed, prev, next, cfg.clone()))
            })
            .await?;

        let was_active = prev_active == removed.id;
        self.account_health.lock().await.clear(&removed.id);

        // Shut down the active ACP process BEFORE deleting the isolated directory so open file
        // handles (especially on Windows) do not cause credential cleanup to fail.
        if was_active {
            self.reset_acp_backend().await;
            self.emit_account_switched(&prev_active, &new_active, "account removed", false, None);
        }

        // Only delete the isolated directory when `isolated_home == true` (NEVER touch real $HOME).
        let mut logout_warning: Option<String> = None;
        let mut cleanup_warning: Option<String> = None;
        if self.persist_config && removed.isolated_home {
            if let Err(err) = run_cli_logout(&cfg_snap, &removed).await {
                logout_warning = Some(format!("{err:#}"));
            }
            purge_isolated_account_tokens(&removed.id, cfg_snap.app_data_dir.as_deref())?;
            let dir = account_root_dir(&removed.id);
            if dir.exists()
                && let Err(err) = remove_dir_all_resilient(&dir)
            {
                // Tokens are already purged and the account is already removed from config.json;
                // if an external process still holds a handle on Windows, surface a warning rather
                // than failing an already-committed removal.
                warn!(
                    "Removed account '{}' and purged tokens, but could not delete {}: {err}",
                    removed.id,
                    dir.display()
                );
                cleanup_warning = Some(format!(
                    "failed to remove {}: {err}",
                    dir.display()
                ));
            }
        }

        let mut resp = json!({
            "removed": removed.id,
            "activeAccount": new_active,
        });
        if let Some(warn_msg) = logout_warning {
            resp["logoutWarning"] = json!(warn_msg);
        }
        if let Some(warn_msg) = cleanup_warning {
            resp["cleanupWarning"] = json!(warn_msg);
        }
        Ok(resp)
    }

    pub async fn set_account_enabled(&self, raw_id: &str, enabled: bool) -> Result<Value> {
        let _op_guard = self.account_op_lock.lock().await;
        let (acct, prev_active, new_active) = self
            .mutate_config(|cfg| {
                let prev = cfg.active_account.clone();
                let acct = cfg.set_account_disabled(raw_id, !enabled)?;
                let next = cfg.active_account.clone();
                Ok((acct, prev, next))
            })
            .await?;

        if enabled {
            self.account_health.lock().await.clear(&acct.id);
        }
        if prev_active != new_active {
            self.reset_acp_backend().await;
            self.emit_account_switched(&prev_active, &new_active, "account disabled", false, None);
        }

        Ok(json!({
            "account": acct.id,
            "disabled": acct.disabled,
            "activeAccount": new_active,
        }))
    }

    pub async fn set_failover_config(
        &self,
        enabled: Option<bool>,
        cooldown_secs: Option<u64>,
    ) -> Result<Value> {
        let _op_guard = self.account_op_lock.lock().await;
        let (auto_failover, failover_cooldown_secs) = self
            .mutate_config(|cfg| {
                if let Some(en) = enabled {
                    cfg.auto_failover = en;
                }
                if let Some(secs) = cooldown_secs {
                    cfg.failover_cooldown_secs = secs.clamp(15, 3600);
                }
                Ok((cfg.auto_failover, cfg.failover_cooldown_secs))
            })
            .await?;
        Ok(json!({
            "autoFailover": auto_failover,
            "failoverCooldownSecs": failover_cooldown_secs,
        }))
    }

    pub async fn login_account(&self, raw_id: Option<&str>, method: &str) -> Result<Value> {
        // Use direct `agy login` for Google OAuth (`oauth-personal`) so sign-in opens Google OAuth
        // directly in the browser instead of ACP's embedded `/onboarding` SPA.
        if self.use_cli_oauth_login && method == "oauth-personal" {
            let (target, agy_bin) = {
                let cfg = self.config.read().await;
                let target = match raw_id {
                    Some(id) => {
                        let norm = validate_account_id(id)?;
                        cfg.find_account(&norm)
                            .cloned()
                            .ok_or_else(|| anyhow::anyhow!("Unknown account '{norm}'"))?
                    }
                    None => cfg.active_account_profile(),
                };
                if target.disabled {
                    anyhow::bail!(
                        "Account '{}' is disabled. Enable it first with `/agyrs account enable {}`",
                        target.id,
                        target.id
                    );
                }
                (target, cfg.resolve_agy_bin()?)
            };

            let probe = run_browser_oauth_login(&agy_bin, &target).await?;

            let _op_guard = self.account_op_lock.lock().await;
            self.account_health.lock().await.clear(&target.id);

            let (prev_active, is_now_active) = self
                .mutate_config(|cfg| {
                    let prev = cfg.active_account.clone();
                    let Some(live_target) = cfg.find_account(&target.id).cloned() else {
                        anyhow::bail!("Account '{}' was removed while signing in", target.id);
                    };
                    if live_target.disabled {
                        anyhow::bail!(
                            "Account '{}' was disabled while signing in",
                            live_target.id
                        );
                    }
                    if probe.email.is_some() {
                        cfg.update_account_metadata(&target.id, probe.email.clone(), None);
                    }
                    if raw_id.is_some() && cfg.active_account != target.id {
                        cfg.set_active_account(&target.id)?;
                    }
                    let is_now_active = cfg.active_account == target.id;
                    Ok((prev, is_now_active))
                })
                .await?;

            if is_now_active {
                self.reset_acp_backend().await;
            }
            if raw_id.is_some() && prev_active != target.id {
                self.emit_account_switched(&prev_active, &target.id, "signed in", false, None);
            }

            return Ok(json!({
                "account": target.id,
                "method": method,
                "email": probe.email.or(target.email),
                "signedIn": probe.signed_in,
                "result": { "via": "agy-login" },
            }));
        }

        let _op_guard = self.account_op_lock.lock().await;
        self.login_account_locked(raw_id, method).await
    }

    async fn revert_login_switch(&self, prev_active: &str) {
        let current = self.config.read().await.active_account.clone();
        let _ = self
            .mutate_config(|cfg| {
                let _ = cfg.set_active_account(prev_active);
                Ok(())
            })
            .await;
        self.reset_acp_backend().await;
        if current != prev_active {
            self.emit_account_switched(
                &current,
                prev_active,
                "login failed; reverted",
                false,
                None,
            );
        }
    }

    async fn login_account_locked(&self, raw_id: Option<&str>, method: &str) -> Result<Value> {
        let prev_active = self.config.read().await.active_account.clone();
        let mut switched_for_login = false;
        let expected_id = if let Some(id) = raw_id {
            let norm = validate_account_id(id)?;
            if prev_active != norm {
                self.switch_account_locked(&norm).await?;
                switched_for_login = true;
            }
            Some(norm)
        } else {
            None
        };

        let (account_id, backend) = match self.ensure_acp_with_account().await {
            Ok(pair) => pair,
            Err(err) => {
                if switched_for_login {
                    self.revert_login_switch(&prev_active).await;
                }
                return Err(err);
            }
        };
        if let Some(want) = &expected_id
            && &account_id != want
        {
            if switched_for_login {
                self.revert_login_switch(&prev_active).await;
            }
            anyhow::bail!(
                "Active account changed to '{account_id}' before authenticating '{want}'; aborting login"
            );
        }
        let res = match backend.authenticate(method).await {
            Ok(r) => r,
            Err(err) => {
                if switched_for_login {
                    self.revert_login_switch(&prev_active).await;
                }
                return Err(err);
            }
        };
        self.account_health.lock().await.clear(&account_id);

        // Probe signed-in email for `account_id` specifically (never ambient active_account) and persist it.
        let (agy_bin_opt, acct_profile) = {
            let cfg = self.config.read().await;
            (
                cfg.resolve_agy_bin().ok(),
                cfg.find_account(&account_id).cloned(),
            )
        };
        let mut email = acct_profile.as_ref().and_then(|a| a.email.clone());
        let mut signed_in: Option<bool> = None;
        let mut probe_warning: Option<String> = None;
        if let (Some(bin), Some(profile)) = (agy_bin_opt, acct_profile) {
            match probe_account_status(&bin, &profile).await {
                Ok(probe) => {
                    if !probe.signed_in {
                        if switched_for_login {
                            self.revert_login_switch(&prev_active).await;
                        }
                        anyhow::bail!(
                            "Authentication completed, but account '{account_id}' is still not signed in"
                        );
                    }
                    signed_in = Some(true);
                    if probe.email.is_some() {
                        email = probe.email.clone();
                        let _ = self
                            .mutate_config(|cfg| {
                                cfg.update_account_metadata(&account_id, probe.email, None);
                                Ok(())
                            })
                            .await;
                    }
                }
                Err(err) => {
                    probe_warning = Some(format!("{err:#}"));
                }
            }
        }

        let mut out = json!({
            "account": account_id,
            "method": method,
            "email": email,
            "signedIn": signed_in,
            "verified": signed_in == Some(true),
            "result": res,
        });
        if let Some(warn_msg) = probe_warning {
            out["probeWarning"] = json!(warn_msg);
        }
        Ok(out)
    }

    pub async fn logout_account(&self, raw_id: Option<&str>) -> Result<Value> {
        let _op_guard = self.account_op_lock.lock().await;
        let (target, is_active, cfg_snap) = {
            let cfg = self.config.read().await;
            let target = match raw_id {
                Some(id) => {
                    let norm = validate_account_id(id)?;
                    cfg.find_account(&norm)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("Unknown account '{norm}'"))?
                }
                None => cfg.active_account_profile(),
            };
            let is_active = target.id == cfg.active_account;
            (target, is_active, cfg.clone())
        };

        let mut warnings: Vec<String> = Vec::new();
        let mut result = json!({});

        // Only call ACP `logout` if a backend for `target.id` is ALREADY running — never spawn a
        // brand-new `agy acp` process solely to log out.
        let running_backend = {
            let guard = self.acp.lock().await;
            guard
                .as_ref()
                .filter(|a| a.account_id == target.id)
                .map(|a| Arc::clone(&a.backend))
        };

        if let Some(backend) = running_backend {
            if backend.is_alive().await {
                match backend.logout().await {
                    Ok(res) => result = res,
                    Err(err) => {
                        warn!(account = %target.id, "ACP logout RPC failed: {err:#}");
                        warnings.push(format!("ACP logout failed: {err:#}"));
                    }
                }
            }
            self.reset_acp_backend().await;
        } else if is_active {
            self.reset_acp_backend().await;
        }

        // Run CLI logout & purge isolated tokens (critical on Windows where profiles copy files).
        if self.persist_config {
            if let Err(err) = run_cli_logout(&cfg_snap, &target).await {
                warn!(account = %target.id, "CLI logout failed: {err:#}");
                warnings.push(format!("CLI logout failed: {err:#}"));
            }
            if target.isolated_home {
                purge_isolated_account_tokens(&target.id, cfg_snap.app_data_dir.as_deref())?;
            }
        }

        self.account_health.lock().await.clear(&target.id);
        let _ = self
            .mutate_config(|cfg| {
                cfg.clear_account_metadata(&target.id);
                Ok(())
            })
            .await;

        let mut out = json!({
            "account": target.id,
            "result": result,
        });
        if !warnings.is_empty() {
            out["warnings"] = json!(warnings);
        }
        Ok(out)
    }

    pub async fn probe_usage(&self, raw_id: Option<&str>) -> Result<Value> {
        let cfg = self.config_snapshot().await;
        let bin = cfg.resolve_agy_bin()?;
        let targets = match raw_id {
            Some(id) => {
                let norm = validate_account_id(id)?;
                let acct = cfg
                    .find_account(&norm)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("Unknown account '{norm}'"))?;
                vec![acct]
            }
            None => cfg.accounts.clone(),
        };

        let mut set = tokio::task::JoinSet::new();
        for acct in targets {
            let bin = bin.clone();
            set.spawn(async move {
                let status = probe_account_status(&bin, &acct).await.ok();
                let usage = match &status {
                    Some(p) if !p.signed_in => Err("not signed in".to_string()),
                    _ => probe_account_usage(&bin, &acct)
                        .await
                        .map_err(|e| format!("{e:#}")),
                };
                (acct, status, usage)
            });
        }

        let mut results = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok((acct, status, usage)) = joined {
                let mut row = json!({
                    "id": acct.id,
                    "active": acct.id == cfg.active_account,
                    "disabled": acct.disabled,
                    "email": status.as_ref().and_then(|s| s.email.clone()).or(acct.email),
                    "signedIn": status.as_ref().map(|s| s.signed_in),
                });
                match usage {
                    Ok(entries) => row["usage"] = serde_json::to_value(entries)?,
                    Err(err) => row["error"] = json!(err),
                }
                results.push(row);
            }
        }

        // Preserve config account order.
        let order: HashMap<&str, usize> = cfg
            .accounts
            .iter()
            .enumerate()
            .map(|(i, a)| (a.id.as_str(), i))
            .collect();
        results.sort_by_key(|r| {
            r.get("id")
                .and_then(|v| v.as_str())
                .and_then(|id| order.get(id).copied())
                .unwrap_or(usize::MAX)
        });

        Ok(json!({
            "activeAccount": cfg.active_account,
            "autoFailover": cfg.auto_failover,
            "accounts": results,
        }))
    }

    fn emit_account_switched(
        &self,
        from: &str,
        to: &str,
        reason: &str,
        automatic: bool,
        cooldown_secs: Option<u64>,
    ) {
        let _ = self.outbound_tx.send(OutboundEvent::AccountSwitched {
            from: from.to_string(),
            to: to.to_string(),
            reason: reason.to_string(),
            automatic,
            cooldown_secs,
        });
    }

    /// Single-flight automatic failover from `failed_account_id` to the next eligible enabled account.
    ///
    /// If a concurrent turn already switched away from `failed_account_id` to an untried account,
    /// adopts that new account without double-failing over or emitting duplicate switch events.
    async fn try_failover(
        &self,
        failed_account_id: &str,
        reason: FailoverReason,
        err_msg: &str,
        tried: &HashSet<String>,
    ) -> Option<String> {
        let _guard = self.account_op_lock.lock().await;
        let now = Instant::now();

        let (live_active, auto_failover, cooldown_default, accounts) = {
            let cfg = self.config.read().await;
            (
                cfg.active_account.clone(),
                cfg.auto_failover,
                cfg.failover_cooldown_secs,
                cfg.accounts.clone(),
            )
        };

        if !auto_failover || accounts.iter().filter(|a| !a.disabled).count() <= 1 {
            return None;
        }

        // Another concurrent turn already moved off `failed_account_id` onto an untried account.
        if live_active != failed_account_id && !tried.contains(&live_active) {
            return Some(live_active);
        }

        let cooldown_secs = {
            let mut health = self.account_health.lock().await;
            health.record_failure(failed_account_id, reason, err_msg, cooldown_default, now)
        };

        let next_id = {
            let health = self.account_health.lock().await;
            health.pick_next_candidate(&accounts, failed_account_id, tried, now)
        }?;

        if let Err(err) = self
            .mutate_config(|cfg| {
                cfg.set_active_account(&next_id)?;
                Ok(())
            })
            .await
        {
            warn!(
                from = %failed_account_id,
                to = %next_id,
                "auto-failover failed to persist active_account: {err:#}"
            );
            return None;
        }

        warn!(
            from = %failed_account_id,
            to = %next_id,
            reason = reason.label(),
            cooldown_secs,
            "auto-failover switching active Antigravity account"
        );

        self.reset_acp_backend_for_failover().await;
        self.emit_account_switched(
            failed_account_id,
            &next_id,
            reason.label(),
            true,
            Some(cooldown_secs),
        );

        Some(next_id)
    }

    /// Synchronously register a turn's cancellation channel BEFORE spawning `run_turn` so an
    /// early `cancel_turn` IPC command can never race ahead and be lost.
    pub async fn register_turn(&self, turn_id: &str) -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        self.active_turns
            .lock()
            .await
            .insert(turn_id.to_string(), tx);
        rx
    }

    pub async fn unregister_turn(&self, turn_id: &str) {
        self.active_turns.lock().await.remove(turn_id);
    }

    pub async fn cancel_turn(&self, turn_id: &str) {
        if let Some(tx) = self.active_turns.lock().await.get(turn_id) {
            let _ = tx.send(true);
        }
    }

    async fn cancel_all_turns(&self) {
        let map = self.active_turns.lock().await;
        for tx in map.values() {
            let _ = tx.send(true);
        }
    }

    pub async fn close_session(&self, omp_session_id: &str) {
        self.session_delta_cache.lock().await.remove(omp_session_id);
        let sess_arc = self.sessions.lock().await.remove(omp_session_id);
        let Some(sess_arc) = sess_arc else { return };
        let mut sess = sess_arc.lock().await;
        if let Some(bridge) = &sess.bridge {
            self.mcp_server.unregister(&bridge.bridge_id).await;
        }
        sess.in_flight.take();
        sess.cancelling_prompt.take();
        let backend_opt = {
            let guard = self.acp.lock().await;
            guard
                .as_ref()
                .filter(|active| active.account_id == sess.account_id)
                .map(|active| Arc::clone(&active.backend))
        };
        if let Some(backend) = backend_opt {
            let _ = backend.session_cancel(&sess.acp_session_id);
            let _ = backend.session_close(&sess.acp_session_id).await;
        }
    }

    pub async fn shutdown(&self) {
        self.cancel_all_turns().await;
        self.permission_broker.cancel_all().await;
        self.session_delta_cache.lock().await.clear();
        self.reset_acp_backend().await;
    }

    pub async fn active_session_count(&self) -> usize {
        self.sessions.lock().await.len()
    }

    pub fn emit_turn_event(&self, event: TurnStreamEvent) {
        let _ = self.outbound_tx.send(OutboundEvent::TurnEvent { payload: event });
    }

    pub async fn run_turn(
        self: Arc<Self>,
        req: TurnRequest,
        mut cancel_rx: watch::Receiver<bool>,
    ) {
        let turn_id = req.turn_id.clone();
        let session_id = req.session_id.clone();
        let ephemeral = req.ephemeral;

        let res = self.run_turn_inner(req, &mut cancel_rx).await;

        self.unregister_turn(&turn_id).await;

        match res {
            Ok(TurnOutcome::Completed) => {
                if ephemeral {
                    self.close_session(&session_id).await;
                }
            }
            Ok(TurnOutcome::PausedForTools) => {}
            Ok(TurnOutcome::Aborted) => {
                if ephemeral {
                    self.close_session(&session_id).await;
                }
            }
            Err(err) => {
                let aborted = *cancel_rx.borrow();
                self.emit_turn_event(TurnStreamEvent::Error {
                    turn_id,
                    message: if aborted {
                        "Aborted".to_string()
                    } else {
                        format!("{err:#}")
                    },
                    aborted,
                });
                if ephemeral {
                    self.close_session(&session_id).await;
                }
            }
        }
    }

    async fn resolve_effective_inputs(
        &self,
        req: &TurnRequest,
    ) -> (Vec<OmpToolDef>, Option<String>) {
        let existing_arc = self.sessions.lock().await.get(&req.session_id).cloned();
        let (cached_tools, cached_sys) = if let Some(arc) = &existing_arc {
            let s = arc.lock().await;
            (Some(s.cached_tools.clone()), s.cached_system_prompt.clone())
        } else if let Some((t, sp)) = self.session_delta_cache.lock().await.get(&req.session_id) {
            (Some(t.clone()), sp.clone())
        } else {
            (None, None)
        };

        let tools = if req.use_cached_tools {
            cached_tools.unwrap_or_default()
        } else {
            req.tools.clone().unwrap_or_default()
        };

        let sys_prompt = if req.use_cached_system_prompt {
            cached_sys
        } else {
            extract_system_prompt_text(req.system_prompt.as_ref())
                .map(|text| sanitize_system_prompt_for_agy(text.trim()))
        };

        // Keep session delta cache up to date so mid-session account switches or auto-failover
        // never lose tool schemas or system prompt even if JS sends `use_cached_* = true`.
        if !req.ephemeral {
            self.session_delta_cache
                .lock()
                .await
                .insert(req.session_id.clone(), (tools.clone(), sys_prompt.clone()));
        }

        (tools, sys_prompt)
    }

    async fn run_turn_inner(
        &self,
        req: TurnRequest,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<TurnOutcome> {
        if *cancel_rx.borrow() {
            self.emit_aborted(&req.turn_id);
            return Ok(TurnOutcome::Aborted);
        }

        let cwd = req
            .cwd
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let (effective_tools, effective_sys_prompt) = self.resolve_effective_inputs(&req).await;
        let tool_fp = fingerprint_tools(&effective_tools);
        let sys_hash = hash_str(effective_sys_prompt.as_deref().unwrap_or(""));

        let mut tried_accounts: HashSet<String> = HashSet::new();
        let mut attempt_errors: Vec<(String, String)> = Vec::new();

        loop {
            if *cancel_rx.borrow() {
                self.emit_aborted(&req.turn_id);
                return Ok(TurnOutcome::Aborted);
            }

            let attempted_account = self.config.read().await.active_account.clone();
            let (account_id, backend) = match self.ensure_acp_with_account().await {
                Ok(pair) => pair,
                Err(err) => {
                    let msg = format!("{err:#}");
                    tried_accounts.insert(attempted_account.clone());
                    attempt_errors.push((attempted_account.clone(), msg.clone()));
                    if let Some(reason) = classify_failover_error(&msg)
                        && self
                            .try_failover(&attempted_account, reason, &msg, &tried_accounts)
                            .await
                            .is_some()
                    {
                        continue;
                    }
                    return Err(format_turn_errors(&attempt_errors));
                }
            };

            if *cancel_rx.borrow() {
                self.emit_aborted(&req.turn_id);
                return Ok(TurnOutcome::Aborted);
            }

            tried_accounts.insert(account_id.clone());

            match self
                .run_turn_attempt(
                    backend,
                    &account_id,
                    &req,
                    &cwd,
                    &effective_tools,
                    &effective_sys_prompt,
                    tool_fp,
                    sys_hash,
                    cancel_rx,
                )
                .await
            {
                Ok(AttemptOutcome::Turn(outcome)) => {
                    if !matches!(outcome, TurnOutcome::Aborted) {
                        self.account_health.lock().await.record_success(&account_id);
                    }
                    return Ok(outcome);
                }
                Ok(AttemptOutcome::Failed {
                    message,
                    emitted_any_content,
                }) => {
                    if *cancel_rx.borrow() {
                        self.emit_aborted(&req.turn_id);
                        return Ok(TurnOutcome::Aborted);
                    }

                    // If another concurrent turn already failed over off `account_id` while we were
                    // waiting (and we haven't emitted any tokens yet), seamlessly follow onto it.
                    if !emitted_any_content {
                        let live_active = self.config.read().await.active_account.clone();
                        if live_active != account_id && !tried_accounts.contains(&live_active) {
                            attempt_errors.push((account_id, message));
                            continue;
                        }
                    }

                    if let Some(reason) = classify_failover_error(&message) {
                        let switched_to = self
                            .try_failover(&account_id, reason, &message, &tried_accounts)
                            .await;
                        if !emitted_any_content && switched_to.is_some() {
                            attempt_errors.push((account_id, message));
                            continue;
                        }
                        if emitted_any_content {
                            let suffix = match switched_to {
                                Some(next) => format!(
                                    " (auto-failover armed next account '{next}' for subsequent turns)"
                                ),
                                None => String::new(),
                            };
                            self.emit_turn_event(TurnStreamEvent::Error {
                                turn_id: req.turn_id.clone(),
                                message: format!("{message}{suffix}"),
                                aborted: false,
                            });
                            return Ok(TurnOutcome::Completed);
                        }
                    }

                    attempt_errors.push((account_id, message));
                    let final_err = format_turn_errors(&attempt_errors);
                    self.emit_turn_event(TurnStreamEvent::Error {
                        turn_id: req.turn_id.clone(),
                        message: format!("{final_err:#}"),
                        aborted: false,
                    });
                    return Ok(TurnOutcome::Completed);
                }
                Err(err) => {
                    if *cancel_rx.borrow() {
                        self.emit_aborted(&req.turn_id);
                        return Ok(TurnOutcome::Aborted);
                    }
                    let msg = format!("{err:#}");
                    if let Some(reason) = classify_failover_error(&msg)
                        && self
                            .try_failover(&account_id, reason, &msg, &tried_accounts)
                            .await
                            .is_some()
                    {
                        attempt_errors.push((account_id, msg));
                        continue;
                    }
                    attempt_errors.push((account_id, msg));
                    return Err(format_turn_errors(&attempt_errors));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_turn_attempt(
        &self,
        backend: Arc<dyn AcpBackend>,
        account_id: &str,
        req: &TurnRequest,
        cwd: &Path,
        effective_tools: &[OmpToolDef],
        effective_sys_prompt: &Option<String>,
        tool_fp: u64,
        sys_hash: u64,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<AttemptOutcome> {
        let cfg = self.config_snapshot().await;
        let existing_arc = {
            let map = self.sessions.lock().await;
            map.get(&req.session_id).cloned()
        };

        // Determine if existing session can be reused (must also belong to the same account).
        let mut need_new_session = true;
        if let Some(arc) = &existing_arc {
            let existing = arc.lock().await;
            let same_env = existing.account_id == account_id
                && existing.cwd == cwd
                && existing.tool_mode == cfg.tool_mode
                && existing.tool_fingerprint == tool_fp
                && existing.system_prompt_hash == sys_hash;
            if same_env && existing.sync.prefix_matches(&req.messages) {
                need_new_session = false;
            }
        }

        let sess_arc = if need_new_session {
            if let Some(old_arc) = self.sessions.lock().await.remove(&req.session_id) {
                let mut old = old_arc.lock().await;
                if let Some(bridge) = &old.bridge {
                    self.mcp_server.unregister(&bridge.bridge_id).await;
                }
                old.in_flight.take();
                old.cancelling_prompt.take();
                if old.account_id == account_id {
                    let _ = backend.session_cancel(&old.acp_session_id);
                    let _ = backend.session_close(&old.acp_session_id).await;
                }
            }

            let (bridge_opt, mcp_servers, renamed) =
                if cfg.tool_mode == ToolMode::Bridged && !effective_tools.is_empty() {
                    let bridge = SessionBridge::new(effective_tools);
                    self.mcp_server.register(Arc::clone(&bridge)).await;
                    let url = self.mcp_server.url_for(&bridge.bridge_id);
                    let renamed = bridge.renamed_tools();
                    let server = McpHttpServer::new(OMP_MCP_SERVER_NAME, url, &bridge.bearer_token);
                    (Some(bridge), vec![server], renamed)
                } else {
                    (None, vec![], vec![])
                };

            let sys_append = build_system_prompt_append(
                effective_sys_prompt.as_deref(),
                cfg.tool_mode,
                effective_tools,
                &renamed,
            );

            let created = match backend
                .session_new(cwd, mcp_servers, Some(&sys_append))
                .await
            {
                Ok(c) => c,
                Err(err) => {
                    if let Some(bridge) = &bridge_opt {
                        self.mcp_server.unregister(&bridge.bridge_id).await;
                    }
                    return Err(err).context("failed to create ACP session");
                }
            };
            self.backend_warmed.store(true, Ordering::SeqCst);

            // If cancelled or switched to another account while `session/new` was in flight,
            // unregister the bridge bearer token immediately instead of leaking a stale session.
            let backend_still_matches = self
                .acp
                .lock()
                .await
                .as_ref()
                .is_some_and(|a| a.account_id == account_id && Arc::ptr_eq(&a.backend, &backend));
            if *cancel_rx.borrow() || !backend_still_matches {
                if let Some(bridge) = &bridge_opt {
                    self.mcp_server.unregister(&bridge.bridge_id).await;
                }
                let _ = backend.session_close(&created.session_id).await;
                if *cancel_rx.borrow() {
                    self.emit_aborted(&req.turn_id);
                    return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
                }
                return Ok(AttemptOutcome::Failed {
                    message: "Active account changed while creating ACP session".to_string(),
                    emitted_any_content: false,
                });
            }

            let (initial_model, initial_effort) =
                extract_current_model_and_effort(&created.config_options);

            let managed = Arc::new(Mutex::new(ManagedSession {
                account_id: account_id.to_string(),
                acp_session_id: created.session_id,
                cwd: cwd.to_path_buf(),
                bridge: bridge_opt,
                cached_tools: effective_tools.to_vec(),
                cached_system_prompt: effective_sys_prompt.clone(),
                tool_fingerprint: tool_fp,
                system_prompt_hash: sys_hash,
                tool_mode: cfg.tool_mode,
                current_model: initial_model,
                current_effort: initial_effort,
                sync: ConversationSync::new(),
                in_flight: None,
                cancelling_prompt: None,
            }));

            self.sessions
                .lock()
                .await
                .insert(req.session_id.clone(), Arc::clone(&managed));
            managed
        } else {
            existing_arc.unwrap()
        };

        if *cancel_rx.borrow() {
            self.emit_aborted(&req.turn_id);
            return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
        }

        let mut sess = sess_arc.lock().await;

        // 1. Check whether we are resuming an in-flight ACP prompt with OMP `toolResult`s.
        let mut resumed_in_flight = false;
        if sess.in_flight.is_some()
            && let Some(bridge) = &sess.bridge
        {
            let new_msgs = sess.sync.unsynced(&req.messages);
            let mut matched_results = Vec::new();
            let mut has_user_steering = false;

            for m in new_msgs {
                let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
                if role == "toolResult" {
                    if let Some(tc_id) = m.get("toolCallId").and_then(|v| v.as_str())
                        && bridge.has_pending_call_id(tc_id)
                    {
                        let is_err = m
                            .get("isError")
                            .and_then(|v| v.as_bool())
                            .or_else(|| m.pointer("/details/isError").and_then(|v| v.as_bool()))
                            .unwrap_or(false);
                        let mcp_res = omp_tool_result_to_mcp(
                            m.get("content").unwrap_or(&Value::Null),
                            is_err,
                        );
                        matched_results.push((tc_id.to_string(), mcp_res));
                    }
                } else if role != "assistant" {
                    has_user_steering = true;
                }
            }

            if !matched_results.is_empty() && !has_user_steering {
                for (tc_id, mcp_res) in matched_results {
                    bridge.resolve_tool_result(&tc_id, mcp_res);
                }
                resumed_in_flight = true;
            } else {
                // User interrupted, steered mid-batch, or OMP injected a non-toolResult message
                // (e.g. dynamic rules): cancel old in-flight prompt cleanly WITHOUT first
                // unblocking its pending MCP calls, and wait for cancellation to settle before
                // starting the fresh `session/prompt`.
                debug!("cancelling stale in-flight ACP prompt before starting fresh turn");
                let _ = backend.session_cancel(&sess.acp_session_id);
                bridge.fail_all_pending("Previous tool turn interrupted by new user input");
                if let Some(stale) = sess.in_flight.take() {
                    park_cancelling_prompt(&mut sess, stale.stream);
                }
            }
        }

        // 2. If not resuming an in-flight prompt, wait for any prior cancellation to settle,
        //    sync model/effort, and start a new `session/prompt`.
        let mut model_set_err: Option<String> = None;
        if !resumed_in_flight {
            if !await_cancelling_prompt(&mut sess, cancel_rx).await {
                self.emit_aborted(&req.turn_id);
                return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
            }

            let desired_effort = {
                let models = self.models_cache.read().await;
                resolve_effort(
                    &models,
                    &req.model_id,
                    req.reasoning.as_deref(),
                    req.disable_reasoning,
                )
            };

            if sess.current_model.as_deref() != Some(req.model_id.as_str()) {
                match backend
                    .session_set_config_option(&sess.acp_session_id, "model", &req.model_id)
                    .await
                {
                    Ok(opts) => {
                        let (m, e) = extract_current_model_and_effort(&opts);
                        // Only cache what ACP actually confirmed; when `agy` is offline and its
                        // model catalog is empty, `opts` omits `model` and caching `req.model_id`
                        // optimistically would prevent subsequent turns from re-applying it once
                        // connectivity recovers.
                        sess.current_model = m;
                        if e.is_some() {
                            sess.current_effort = e;
                        }
                    }
                    Err(err) => {
                        let err_text = format!("{err:#}");
                        warn!(model = %req.model_id, "failed to set ACP model: {err_text}");
                        model_set_err = Some(err_text);
                    }
                }
            }
            if let Some(eff) = &desired_effort
                && sess.current_effort.as_deref() != Some(eff.as_str())
            {
                match backend
                    .session_set_config_option(&sess.acp_session_id, "thought_level", eff)
                    .await
                {
                    Ok(opts) => {
                        let (m, e) = extract_current_model_and_effort(&opts);
                        if m.is_some() {
                            sess.current_model = m;
                        }
                        sess.current_effort = e;
                    }
                    Err(err) => {
                        warn!(effort = %eff, "failed to set ACP thought_level: {err:#}");
                    }
                }
            }

            if *cancel_rx.borrow() {
                self.emit_aborted(&req.turn_id);
                return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
            }

            let prompt_blocks = sess
                .sync
                .build_prompt_blocks(&req.messages, req.tool_choice.as_ref());

            let stream = backend.start_prompt(sess.acp_session_id.clone(), prompt_blocks);
            sess.in_flight = Some(InFlightPrompt {
                stream,
                usage: UsageTracker::default(),
            });
        }

        // 3. Drive the in-flight prompt until bridged tool batch, completion, failure, or cancellation.
        let coalesce = Duration::from_millis(cfg.batch_coalesce_ms.clamp(5, 500));
        let mut cancel_retry_idx = 0usize;
        let mut outcome = loop {
            let attempt = self
                .drive_in_flight(backend.as_ref(), &mut sess, &req.turn_id, coalesce, cancel_rx)
                .await;

            let retry_cancelling = !resumed_in_flight
                && cancel_retry_idx < CANCELLING_RETRY_BACKOFF_MS.len()
                && matches!(
                    &attempt,
                    AttemptOutcome::Failed {
                        message,
                        emitted_any_content: false,
                    } if is_prompt_cancelling_error(message)
                );

            if !retry_cancelling {
                break attempt;
            }

            let delay = Duration::from_millis(CANCELLING_RETRY_BACKOFF_MS[cancel_retry_idx]);
            cancel_retry_idx += 1;
            debug!(
                session_id = %sess.acp_session_id,
                retry = cancel_retry_idx,
                delay_ms = delay.as_millis() as u64,
                "ACP session still finishing previous cancellation; retrying session/prompt"
            );

            tokio::select! {
                biased;
                _ = wait_for_cancel(cancel_rx) => {
                    self.emit_aborted(&req.turn_id);
                    break AttemptOutcome::Turn(TurnOutcome::Aborted);
                }
                _ = tokio::time::sleep(delay) => {}
            }

            let prompt_blocks = sess
                .sync
                .build_prompt_blocks(&req.messages, req.tool_choice.as_ref());
            let stream = backend.start_prompt(sess.acp_session_id.clone(), prompt_blocks);
            sess.in_flight = Some(InFlightPrompt {
                stream,
                usage: UsageTracker::default(),
            });
        };

        // Only commit `req.messages` once the turn succeeds or pauses for tools, so failed or
        // aborted turns never leave unsent messages marked as synced.
        match &mut outcome {
            AttemptOutcome::Turn(TurnOutcome::Completed | TurnOutcome::PausedForTools) => {
                sess.sync.commit(&req.messages);
            }
            AttemptOutcome::Failed { message, .. } => {
                let model_confirmed = sess.current_model.as_deref() == Some(req.model_id.as_str());
                if is_missing_model_executor_error(message) || model_set_err.is_some() {
                    sess.current_model = None;
                    sess.current_effort = None;
                }
                *message = enrich_prompt_failure_message(
                    std::mem::take(message),
                    &req.model_id,
                    model_set_err.as_deref(),
                    model_confirmed,
                );
            }
            AttemptOutcome::Turn(TurnOutcome::Aborted) => {}
        }

        Ok(outcome)
    }

    async fn drive_in_flight(
        &self,
        backend: &dyn AcpBackend,
        sess: &mut ManagedSession,
        turn_id: &str,
        coalesce: Duration,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> AttemptOutcome {
        let bridge_opt = sess.bridge.clone();

        let Some(mut inflight) = sess.in_flight.take() else {
            let msg = "No active ACP prompt in flight";
            if let Some(bridge) = &bridge_opt {
                bridge.fail_all_pending(msg);
            }
            return AttemptOutcome::Failed {
                message: msg.to_string(),
                emitted_any_content: false,
            };
        };

        let mut updates_closed = false;
        let mut emitted_any_content = false;

        loop {
            tokio::select! {
                biased;

                _ = wait_for_cancel(cancel_rx) => {
                    let _ = backend.session_cancel(&sess.acp_session_id);
                    if let Some(bridge) = &bridge_opt {
                        bridge.fail_all_pending("Cancelled by user");
                    }
                    park_cancelling_prompt(sess, inflight.stream);
                    self.emit_aborted(turn_id);
                    return AttemptOutcome::Turn(TurnOutcome::Aborted);
                }

                maybe_ev = inflight.stream.updates_rx.recv(), if !updates_closed => {
                    match maybe_ev {
                        Some(ev) => {
                            if self.handle_session_update(&mut inflight, turn_id, ev) {
                                emitted_any_content = true;
                            }
                        }
                        None => updates_closed = true,
                    }
                }

                _ = async {
                    match bridge_opt.as_ref() {
                        Some(b) => b.wait_until_unemitted().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if let Some(bridge) = &bridge_opt {
                        // Brief coalesce window so parallel sibling MCP calls land in the same batch
                        // AND any in-flight `usage_update` notification is captured before emitting.
                        if self.drain_updates_during_window(&mut inflight, turn_id, coalesce).await {
                            emitted_any_content = true;
                        }
                        let batch = bridge.take_unemitted_calls();
                        if !batch.is_empty() {
                            let delta = inflight.usage.take_delta(None);
                            // Keep `inflight` alive on the session for the resumption turn!
                            sess.in_flight = Some(inflight);
                            self.emit_tool_batch(turn_id, batch, delta);
                            return AttemptOutcome::Turn(TurnOutcome::PausedForTools);
                        }
                    }
                }

                done_res = &mut inflight.stream.done_rx => {
                    while let Ok(ev) = inflight.stream.updates_rx.try_recv() {
                        if self.handle_session_update(&mut inflight, turn_id, ev) {
                            emitted_any_content = true;
                        }
                    }
                    match done_res {
                        Ok(Ok(prompt_res)) => {
                            let delta = inflight.usage.take_delta(prompt_res.usage.as_ref());
                            let stop_reason = map_acp_stop_reason(&prompt_res.stop_reason);
                            self.emit_turn_event(TurnStreamEvent::Done {
                                turn_id: turn_id.to_string(),
                                stop_reason: stop_reason.to_string(),
                                usage: delta,
                            });
                            return AttemptOutcome::Turn(TurnOutcome::Completed);
                        }
                        Ok(Err(err_msg)) => {
                            if let Some(bridge) = &bridge_opt {
                                bridge.fail_all_pending(&err_msg);
                            }
                            return AttemptOutcome::Failed {
                                message: err_msg,
                                emitted_any_content,
                            };
                        }
                        Err(_) => {
                            let msg = "ACP prompt worker terminated unexpectedly".to_string();
                            if let Some(bridge) = &bridge_opt {
                                bridge.fail_all_pending(&msg);
                            }
                            return AttemptOutcome::Failed {
                                message: msg,
                                emitted_any_content,
                            };
                        }
                    }
                }
            }
        }
    }

    async fn drain_updates_during_window(
        &self,
        inflight: &mut InFlightPrompt,
        turn_id: &str,
        window: Duration,
    ) -> bool {
        let mut emitted = false;
        let deadline = tokio::time::Instant::now() + window;
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            match tokio::time::timeout(rem, inflight.stream.updates_rx.recv()).await {
                Ok(Some(ev)) => {
                    if self.handle_session_update(inflight, turn_id, ev) {
                        emitted = true;
                    }
                }
                _ => break,
            }
        }
        emitted
    }

    /// Returns `true` if visible content (thinking/text) was emitted to OMP.
    fn handle_session_update(
        &self,
        inflight: &mut InFlightPrompt,
        turn_id: &str,
        ev: SessionUpdateEvent,
    ) -> bool {
        match ev {
            SessionUpdateEvent::AgentThoughtChunk { text, .. } if !text.is_empty() => {
                self.emit_turn_event(TurnStreamEvent::ThinkingDelta {
                    turn_id: turn_id.to_string(),
                    delta: text,
                });
                true
            }
            SessionUpdateEvent::AgentMessageChunk { text, .. } if !text.is_empty() => {
                self.emit_turn_event(TurnStreamEvent::TextDelta {
                    turn_id: turn_id.to_string(),
                    delta: text,
                });
                true
            }
            SessionUpdateEvent::UsageUpdate {
                turn_usage: Some(u),
                ..
            } => {
                inflight.usage.observe_cumulative(&u);
                let live_delta = inflight.usage.peek_delta();
                self.emit_turn_event(TurnStreamEvent::Usage {
                    turn_id: turn_id.to_string(),
                    usage: live_delta,
                });
                false
            }
            _ => false,
        }
    }

    fn emit_tool_batch(&self, turn_id: &str, batch: Vec<EmittedToolCall>, usage: AcpUsage) {
        for call in batch {
            self.emit_turn_event(TurnStreamEvent::ToolCall {
                turn_id: turn_id.to_string(),
                id: call.id,
                name: call.omp_name,
                arguments: call.arguments,
            });
        }
        self.emit_turn_event(TurnStreamEvent::Done {
            turn_id: turn_id.to_string(),
            stop_reason: "toolUse".to_string(),
            usage,
        });
    }

    fn emit_aborted(&self, turn_id: &str) {
        self.emit_turn_event(TurnStreamEvent::Error {
            turn_id: turn_id.to_string(),
            message: "Aborted".to_string(),
            aborted: true,
        });
    }
}

enum TurnOutcome {
    Completed,
    PausedForTools,
    Aborted,
}

enum AttemptOutcome {
    Turn(TurnOutcome),
    Failed {
        message: String,
        emitted_any_content: bool,
    },
}

fn format_turn_errors(errors: &[(String, String)]) -> anyhow::Error {
    if errors.len() <= 1 {
        let msg = errors
            .first()
            .map(|(_, e)| e.clone())
            .unwrap_or_else(|| "Antigravity ACP error".to_string());
        return anyhow::anyhow!("{msg}");
    }
    let summary: Vec<String> = errors
        .iter()
        .map(|(acct, err)| format!("{acct}: {err}"))
        .collect();
    anyhow::anyhow!(
        "All {} Antigravity accounts failed: {}",
        errors.len(),
        summary.join(" | ")
    )
}

async fn wait_for_cancel(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

fn extract_current_model_and_effort(
    options: &[crate::acp::protocol::ConfigOption],
) -> (Option<String>, Option<String>) {
    let model = options
        .iter()
        .find(|c| c.id == "model")
        .and_then(|c| c.current_value.clone())
        .filter(|s| !s.trim().is_empty());
    let effort = options
        .iter()
        .find(|c| c.id == "thought_level")
        .and_then(|c| c.current_value.clone())
        .filter(|s| !s.trim().is_empty());
    (model, effort)
}

const CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
const CANCELLING_RETRY_BACKOFF_MS: &[u64] = &[50, 100, 200, 400, 800, 1000, 1000, 1500];

fn park_cancelling_prompt(sess: &mut ManagedSession, mut stream: PromptStream) {
    // Close and drain updates_rx immediately so the background forwarder does not buffer
    // trailing notifications while waiting for the cancelled `session/prompt` RPC to finish.
    stream.updates_rx.close();
    while stream.updates_rx.try_recv().is_ok() {}
    sess.cancelling_prompt = Some(stream);
}

/// Wait for any previously cancelled `session/prompt` RPC on this ACP session to settle before
/// issuing the next `session/prompt`. Returns `false` if `cancel_rx` fired while waiting.
async fn await_cancelling_prompt(
    sess: &mut ManagedSession,
    cancel_rx: &mut watch::Receiver<bool>,
) -> bool {
    let Some(mut prev) = sess.cancelling_prompt.take() else {
        return true;
    };
    if *cancel_rx.borrow() {
        sess.cancelling_prompt = Some(prev);
        return false;
    }
    debug!(
        session_id = %sess.acp_session_id,
        "waiting for previously cancelled ACP prompt to finish before starting next turn"
    );
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel_rx) => {
            sess.cancelling_prompt = Some(prev);
            false
        }
        res = tokio::time::timeout(CANCEL_SETTLE_TIMEOUT, &mut prev.done_rx) => {
            match res {
                Ok(_) => debug!(
                    session_id = %sess.acp_session_id,
                    "previous cancelled ACP prompt finished cleanly"
                ),
                Err(_) => warn!(
                    session_id = %sess.acp_session_id,
                    "timed out waiting for cancelled ACP prompt to finish; proceeding"
                ),
            }
            true
        }
    }
}

fn is_prompt_cancelling_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("running prompt is being cancelled")
        || lower.contains("being cancelled; wait for it to finish")
}

fn is_missing_model_executor_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("plan model not specified") || lower.contains("failed to construct executor")
}

fn enrich_prompt_failure_message(
    message: String,
    model_id: &str,
    model_set_err: Option<&str>,
    model_confirmed: bool,
) -> String {
    if is_missing_model_executor_error(&message) {
        if let Some(set_err) = model_set_err {
            return format!(
                "{message} (failed to select model '{model_id}': {set_err}; check network connectivity and Antigravity auth)"
            );
        }
        if !model_confirmed {
            return format!(
                "{message} (Antigravity ACP has no model catalog loaded for '{model_id}'; usually caused by offline/timed-out network access to Google APIs or missing auth — retry once online)"
            );
        }
    } else if let Some(set_err) = model_set_err {
        return format!("{message} (model '{model_id}' config error: {set_err})");
    }
    message
}

fn map_acp_stop_reason(raw: &str) -> &'static str {
    match raw {
        "max_tokens" => "length",
        "cancelled" => "aborted",
        _ => "stop",
    }
}

/// Shared doctor JSON schema used by BOTH CLI `agyrs-omp doctor` and IPC `doctor`.
pub fn build_doctor_report_json(
    agy_bin: &str,
    init: &crate::acp::protocol::InitializeResult,
    cache: &ModelsCache,
    cfg: &PluginConfig,
    active_sessions: usize,
) -> Value {
    let active_acct = cfg.active_account_profile();
    json!({
        "ok": true,
        "agyBin": agy_bin,
        "protocolVersion": init.protocol_version,
        "agentInfo": init.agent_info,
        "authMethods": init.auth_methods,
        "activeAccount": active_acct.id,
        "activeAccountEmail": active_acct.email,
        "accountCount": cfg.accounts.len(),
        "enabledAccountCount": cfg.enabled_account_count(),
        "autoFailover": cfg.auto_failover,
        "failoverCooldownSecs": cfg.failover_cooldown_secs,
        "tierName": cache.tier_name,
        "modelCount": cache.models.len(),
        "models": cache.models,
        "toolMode": cfg.tool_mode,
        "permissionMode": cfg.permission_mode,
        "dangerouslySkipPermissions": cfg.should_skip_agy_permissions(cfg.guard_profile()),
        "isolateGeminiDir": cfg.isolate_gemini_dir,
        "includeDefaultCustomizations": cfg.include_default_customizations,
        "batchCoalesceMs": cfg.batch_coalesce_ms,
        "activeSessions": active_sessions,
        "nanoBanana": {
            "available": true,
            "via": "invoke_subagent(image-generator)",
            "dispatcherModel": cfg.image_model
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::client::BoxFuture;
    use crate::acp::protocol::{AgentInfo, ConfigOption, InitializeResult, PromptResult, SessionNewResult};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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
                        used: 1050,
                        size: 1_048_576,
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
                        used: 1140,
                        size: 1_048_576,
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
        assert!(rt.active_turns.lock().await.contains_key("img-turn-1"));

        rt.unregister_turn("img-turn-1").await;
        assert!(!rt.active_turns.lock().await.contains_key("img-turn-1"));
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
        assert!(rt.acp.lock().await.is_none());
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
}
