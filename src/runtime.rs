use crate::acp::client::{AcpBackend, PermissionHandler, PromptStream, StdioAcpBackend, discover_models};
use crate::acp::protocol::{AcpUsage, McpHttpServer, PermissionOutcome, SessionUpdateEvent};
use crate::config::{
    DiscoveredModel, ModelsCache, PermissionMode, PluginConfig, ToolMode, default_fallback_models,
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
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, RwLock, mpsc, oneshot, watch};
use tracing::{debug, warn};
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

struct ManagedSession {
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
}

type BackendConnector = Arc<
    dyn Fn(
            PluginConfig,
            PermissionHandler,
        ) -> crate::acp::client::BoxFuture<'static, Result<Arc<dyn AcpBackend>>>
        + Send
        + Sync,
>;

pub struct Runtime {
    config: Arc<RwLock<PluginConfig>>,
    acp: Mutex<Option<Arc<dyn AcpBackend>>>,
    backend_warmed: AtomicBool,
    connector: BackendConnector,
    mcp_server: Arc<LoopbackMcpServer>,
    sessions: Mutex<HashMap<String, Arc<Mutex<ManagedSession>>>>,
    active_turns: Mutex<HashMap<String, watch::Sender<bool>>>,
    models_cache: RwLock<Vec<DiscoveredModel>>,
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
        Self::with_connector(config, outbound_tx, connector).await
    }

    pub async fn with_connector(
        config: PluginConfig,
        outbound_tx: mpsc::UnboundedSender<OutboundEvent>,
        connector: BackendConnector,
    ) -> Result<Arc<Self>> {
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
            active_turns: Mutex::new(HashMap::new()),
            models_cache: RwLock::new(initial_models),
            permission_broker,
            outbound_tx,
        }))
    }

    pub async fn config_snapshot(&self) -> PluginConfig {
        self.config.read().await.clone()
    }

    pub async fn update_config(&self, patch: ConfigPatch) -> Result<PluginConfig> {
        let mut restart_acp = false;
        let updated = {
            let mut cfg = self.config.write().await;
            if let Some(ref tm) = patch.tool_mode {
                let parsed = ToolMode::from_str(tm)?;
                if parsed != cfg.tool_mode {
                    cfg.tool_mode = parsed;
                    restart_acp = true;
                }
            }
            if let Some(ref pm) = patch.permission_mode {
                let parsed = PermissionMode::from_str(pm)?;
                if parsed != cfg.permission_mode {
                    cfg.permission_mode = parsed;
                    if cfg.tool_mode == ToolMode::NativeAcp {
                        restart_acp = true;
                    }
                }
            }
            if let Some(ref im) = patch.image_model {
                if !im.trim().is_empty() {
                    cfg.image_model = im.trim().to_string();
                }
            }
            if let Some(ms) = patch.batch_coalesce_ms {
                cfg.batch_coalesce_ms = ms.clamp(5, 500);
            }
            if let Some(secs) = patch.tool_call_timeout_secs {
                cfg.tool_call_timeout_secs = secs.max(10);
                self.mcp_server.set_tool_timeout_secs(cfg.tool_call_timeout_secs);
            }
            if let Some(iso) = patch.isolate_gemini_dir {
                if iso != cfg.isolate_gemini_dir {
                    cfg.isolate_gemini_dir = iso;
                    restart_acp = true;
                }
            }
            cfg.save()?;
            cfg.clone()
        };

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

    /// Pre-connect the ACP process AND boot its Go language server + OAuth + model catalog
    /// in the background so the user's first prompt skips the ~1s cold start completely.
    pub async fn warmup(&self, cwd: &Path) -> Result<()> {
        let backend = self.ensure_acp().await?;
        if self
            .backend_warmed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            match discover_models(backend.as_ref(), cwd).await {
                Ok(cache) if !cache.models.is_empty() => {
                    let _ = cache.save();
                    *self.models_cache.write().await = cache.models;
                }
                Ok(_) => {}
                Err(err) => {
                    self.backend_warmed.store(false, Ordering::SeqCst);
                    debug!("background ACP warmup probe failed: {err:#}");
                }
            }
        }
        Ok(())
    }

    pub async fn ensure_acp(&self) -> Result<Arc<dyn AcpBackend>> {
        let mut guard = self.acp.lock().await;
        let mut reconnected = false;
        if let Some(ref backend) = *guard {
            if backend.is_alive().await {
                return Ok(Arc::clone(backend));
            }
            warn!("existing agy acp process is no longer alive; reconnecting");
            reconnected = true;
        }

        let cfg_snapshot = self.config.read().await.clone();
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
        *guard = Some(Arc::clone(&backend));
        self.backend_warmed.store(false, Ordering::SeqCst);
        drop(guard);

        if reconnected {
            // Clear stale ACP session IDs from the dead process so the next turn starts cleanly.
            self.clear_stale_sessions().await;
        }
        Ok(backend)
    }

    async fn clear_stale_sessions(&self) {
        let drained: Vec<Arc<Mutex<ManagedSession>>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for s_arc in drained {
            let mut sess = s_arc.lock().await;
            if let Some(ref bridge) = sess.bridge {
                self.mcp_server.unregister(&bridge.bridge_id).await;
            }
            sess.in_flight.take();
        }
    }

    async fn reset_acp_backend(&self) {
        self.cancel_all_turns().await;
        let drained: Vec<Arc<Mutex<ManagedSession>>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        let old_backend = self.acp.lock().await.take();
        self.backend_warmed.store(false, Ordering::SeqCst);
        for s_arc in drained {
            let mut sess = s_arc.lock().await;
            if let Some(ref bridge) = sess.bridge {
                self.mcp_server.unregister(&bridge.bridge_id).await;
            }
            sess.in_flight.take();
            if let Some(ref acp) = old_backend {
                let _ = acp.session_cancel(&sess.acp_session_id);
                let _ = acp.session_close(&sess.acp_session_id).await;
            }
        }
        if let Some(acp) = old_backend {
            acp.shutdown().await;
        }
    }

    pub async fn refresh_models(&self, cwd: &Path) -> Result<ModelsCache> {
        let backend = self.ensure_acp().await?;
        let cache = discover_models(backend.as_ref(), cwd).await?;
        if !cache.models.is_empty() {
            let _ = cache.save();
            *self.models_cache.write().await = cache.models.clone();
        }
        Ok(cache)
    }

    pub async fn doctor_report(&self, cwd: &Path) -> Result<Value> {
        let cfg = self.config_snapshot().await;
        let agy_bin = cfg
            .resolve_agy_bin()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "not-found".to_string());
        let backend = self.ensure_acp().await?;
        let cache = self.refresh_models(cwd).await?;
        let active_sessions = self.active_session_count().await;
        Ok(build_doctor_report_json(
            &agy_bin,
            backend.init_info(),
            &cache,
            &cfg,
            active_sessions,
        ))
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
        let sess_arc = self.sessions.lock().await.remove(omp_session_id);
        let Some(sess_arc) = sess_arc else { return };
        let mut sess = sess_arc.lock().await;
        if let Some(ref bridge) = sess.bridge {
            self.mcp_server.unregister(&bridge.bridge_id).await;
        }
        sess.in_flight.take();
        if let Some(acp) = self.acp.lock().await.clone() {
            let _ = acp.session_cancel(&sess.acp_session_id);
            let _ = acp.session_close(&sess.acp_session_id).await;
        }
    }

    pub async fn shutdown(&self) {
        self.cancel_all_turns().await;
        self.permission_broker.cancel_all().await;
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

        self.active_turns.lock().await.remove(&turn_id);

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

    async fn run_turn_inner(
        &self,
        req: TurnRequest,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<TurnOutcome> {
        if *cancel_rx.borrow() {
            self.emit_aborted(&req.turn_id);
            return Ok(TurnOutcome::Aborted);
        }

        let backend = self.ensure_acp().await?;
        if *cancel_rx.borrow() {
            self.emit_aborted(&req.turn_id);
            return Ok(TurnOutcome::Aborted);
        }

        let cfg = self.config_snapshot().await;
        let cwd = req
            .cwd
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let existing_arc = {
            let map = self.sessions.lock().await;
            map.get(&req.session_id).cloned()
        };

        // Resolve tools & systemPrompt, honoring JS delta caching when unchanged for this session.
        let (effective_tools, effective_sys_prompt) = {
            let (cached_tools, cached_sys) = if let Some(ref arc) = existing_arc {
                let s = arc.lock().await;
                (Some(s.cached_tools.clone()), s.cached_system_prompt.clone())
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
            (tools, sys_prompt)
        };

        let tool_fp = fingerprint_tools(&effective_tools);
        let sys_hash = hash_str(effective_sys_prompt.as_deref().unwrap_or(""));

        // Determine if existing session can be reused.
        let mut need_new_session = true;
        if let Some(ref arc) = existing_arc {
            let existing = arc.lock().await;
            let same_env = existing.cwd == cwd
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
                if let Some(ref bridge) = old.bridge {
                    self.mcp_server.unregister(&bridge.bridge_id).await;
                }
                old.in_flight.take();
                let _ = backend.session_cancel(&old.acp_session_id);
                let _ = backend.session_close(&old.acp_session_id).await;
            }

            let (bridge_opt, mcp_servers, renamed) =
                if cfg.tool_mode == ToolMode::Bridged && !effective_tools.is_empty() {
                    let bridge = SessionBridge::new(&effective_tools);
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
                &effective_tools,
                &renamed,
            );

            let created = backend
                .session_new(&cwd, mcp_servers, Some(&sys_append))
                .await
                .context("failed to create ACP session")?;
            self.backend_warmed.store(true, Ordering::SeqCst);

            let (initial_model, initial_effort) =
                extract_current_model_and_effort(&created.config_options);

            let managed = Arc::new(Mutex::new(ManagedSession {
                acp_session_id: created.session_id,
                cwd,
                bridge: bridge_opt,
                cached_tools: effective_tools,
                cached_system_prompt: effective_sys_prompt,
                tool_fingerprint: tool_fp,
                system_prompt_hash: sys_hash,
                tool_mode: cfg.tool_mode,
                current_model: initial_model,
                current_effort: initial_effort,
                sync: ConversationSync::new(),
                in_flight: None,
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
            return Ok(TurnOutcome::Aborted);
        }

        let mut sess = sess_arc.lock().await;

        // 1. Check whether we are resuming an in-flight ACP prompt with OMP `toolResult`s.
        let mut resumed_in_flight = false;
        if sess.in_flight.is_some() {
            if let Some(ref bridge) = sess.bridge {
                let new_msgs = sess.sync.unsynced(&req.messages);
                let mut matched_any = false;
                let mut has_user_steering = false;

                for m in new_msgs {
                    let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
                    if role == "toolResult" {
                        if let Some(tc_id) = m.get("toolCallId").and_then(|v| v.as_str()) {
                            if bridge.has_pending_call_id(tc_id) {
                                let is_err = m
                                    .get("isError")
                                    .and_then(|v| v.as_bool())
                                    .or_else(|| {
                                        m.pointer("/details/isError").and_then(|v| v.as_bool())
                                    })
                                    .unwrap_or(false);
                                let mcp_res = omp_tool_result_to_mcp(
                                    m.get("content").unwrap_or(&Value::Null),
                                    is_err,
                                );
                                bridge.resolve_tool_result(tc_id, mcp_res);
                                matched_any = true;
                            }
                        }
                    } else if role != "assistant" {
                        has_user_steering = true;
                    }
                }

                if matched_any && !has_user_steering {
                    resumed_in_flight = true;
                    sess.sync.commit(&req.messages);
                } else {
                    // User interrupted, steered mid-batch, or sent a non-toolResult message:
                    // cancel old in-flight prompt cleanly and fail any unresolved calls.
                    debug!("cancelling stale in-flight ACP prompt before starting fresh turn");
                    let _ = backend.session_cancel(&sess.acp_session_id);
                    bridge.fail_all_pending("Previous tool turn interrupted by new user input");
                    sess.in_flight.take();
                }
            }
        }

        // 2. If not resuming an in-flight prompt, sync model/effort and start a new `session/prompt`.
        if !resumed_in_flight {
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
                        sess.current_model = m.or_else(|| Some(req.model_id.clone()));
                        if e.is_some() {
                            sess.current_effort = e;
                        }
                    }
                    Err(err) => {
                        warn!(model = %req.model_id, "failed to set ACP model: {err:#}");
                    }
                }
            }
            if let Some(ref eff) = desired_effort {
                if sess.current_effort.as_deref() != Some(eff.as_str()) {
                    match backend
                        .session_set_config_option(&sess.acp_session_id, "thought_level", eff)
                        .await
                    {
                        Ok(opts) => {
                            let (_, e) = extract_current_model_and_effort(&opts);
                            sess.current_effort = e.or_else(|| Some(eff.clone()));
                        }
                        Err(err) => {
                            warn!(effort = %eff, "failed to set ACP thought_level: {err:#}");
                        }
                    }
                }
            }

            if *cancel_rx.borrow() {
                self.emit_aborted(&req.turn_id);
                return Ok(TurnOutcome::Aborted);
            }

            let prompt_blocks = sess
                .sync
                .build_prompt_blocks(&req.messages, req.tool_choice.as_ref());
            sess.sync.commit(&req.messages);

            let stream = backend.start_prompt(sess.acp_session_id.clone(), prompt_blocks);
            sess.in_flight = Some(InFlightPrompt {
                stream,
                usage: UsageTracker::default(),
            });
        }

        // 3. Drive the in-flight prompt until bridged tool batch, completion, or cancellation.
        let coalesce = Duration::from_millis(cfg.batch_coalesce_ms.clamp(5, 500));
        let outcome = self
            .drive_in_flight(backend.as_ref(), &mut sess, &req.turn_id, coalesce, cancel_rx)
            .await;

        Ok(outcome)
    }

    async fn drive_in_flight(
        &self,
        backend: &dyn AcpBackend,
        sess: &mut ManagedSession,
        turn_id: &str,
        coalesce: Duration,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> TurnOutcome {
        let bridge_opt = sess.bridge.clone();

        let Some(mut inflight) = sess.in_flight.take() else {
            self.emit_turn_event(TurnStreamEvent::Error {
                turn_id: turn_id.to_string(),
                message: "No active ACP prompt in flight".to_string(),
                aborted: false,
            });
            return TurnOutcome::Completed;
        };

        let mut updates_closed = false;

        loop {
            tokio::select! {
                biased;

                _ = wait_for_cancel(cancel_rx) => {
                    let _ = backend.session_cancel(&sess.acp_session_id);
                    if let Some(ref bridge) = bridge_opt {
                        bridge.fail_all_pending("Cancelled by user");
                    }
                    self.emit_aborted(turn_id);
                    return TurnOutcome::Aborted;
                }

                maybe_ev = inflight.stream.updates_rx.recv(), if !updates_closed => {
                    match maybe_ev {
                        Some(ev) => self.handle_session_update(&mut inflight, turn_id, ev),
                        None => updates_closed = true,
                    }
                }

                _ = async {
                    match bridge_opt.as_ref() {
                        Some(b) => b.wait_until_unemitted().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if let Some(ref bridge) = bridge_opt {
                        // Brief coalesce window so parallel sibling MCP calls land in the same batch
                        // AND any in-flight `usage_update` notification is captured before emitting.
                        self.drain_updates_during_window(&mut inflight, turn_id, coalesce).await;
                        let batch = bridge.take_unemitted_calls();
                        if !batch.is_empty() {
                            let delta = inflight.usage.take_delta(None);
                            // Keep `inflight` alive on the session for the resumption turn!
                            sess.in_flight = Some(inflight);
                            self.emit_tool_batch(turn_id, batch, delta);
                            return TurnOutcome::PausedForTools;
                        }
                    }
                }

                done_res = &mut inflight.stream.done_rx => {
                    while let Ok(ev) = inflight.stream.updates_rx.try_recv() {
                        self.handle_session_update(&mut inflight, turn_id, ev);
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
                        }
                        Ok(Err(err_msg)) => {
                            self.emit_turn_event(TurnStreamEvent::Error {
                                turn_id: turn_id.to_string(),
                                message: err_msg,
                                aborted: false,
                            });
                        }
                        Err(_) => {
                            self.emit_turn_event(TurnStreamEvent::Error {
                                turn_id: turn_id.to_string(),
                                message: "ACP prompt worker terminated unexpectedly".to_string(),
                                aborted: false,
                            });
                        }
                    }
                    return TurnOutcome::Completed;
                }
            }
        }
    }

    async fn drain_updates_during_window(
        &self,
        inflight: &mut InFlightPrompt,
        turn_id: &str,
        window: Duration,
    ) {
        let deadline = tokio::time::Instant::now() + window;
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            match tokio::time::timeout(rem, inflight.stream.updates_rx.recv()).await {
                Ok(Some(ev)) => self.handle_session_update(inflight, turn_id, ev),
                _ => break,
            }
        }
    }

    fn handle_session_update(
        &self,
        inflight: &mut InFlightPrompt,
        turn_id: &str,
        ev: SessionUpdateEvent,
    ) {
        match ev {
            SessionUpdateEvent::AgentThoughtChunk { text, .. } if !text.is_empty() => {
                self.emit_turn_event(TurnStreamEvent::ThinkingDelta {
                    turn_id: turn_id.to_string(),
                    delta: text,
                });
            }
            SessionUpdateEvent::AgentMessageChunk { text, .. } if !text.is_empty() => {
                self.emit_turn_event(TurnStreamEvent::TextDelta {
                    turn_id: turn_id.to_string(),
                    delta: text,
                });
            }
            SessionUpdateEvent::UsageUpdate { turn_usage, .. } => {
                if let Some(u) = turn_usage {
                    inflight.usage.observe_cumulative(&u);
                    let live_delta = inflight.usage.peek_delta();
                    self.emit_turn_event(TurnStreamEvent::Usage {
                        turn_id: turn_id.to_string(),
                        usage: live_delta,
                    });
                }
            }
            _ => {}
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
    json!({
        "ok": true,
        "agyBin": agy_bin,
        "protocolVersion": init.protocol_version,
        "agentInfo": init.agent_info,
        "authMethods": init.auth_methods,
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
        let mut cfg = PluginConfig::default();
        cfg.batch_coalesce_ms = 10;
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
}
