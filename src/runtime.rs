use crate::acp::client::{AcpClient, decode_update};
use crate::acp::protocol::{
    AcpUsage, JsonRpcError, McpHttpServer, PermissionRequestParams, PromptResult,
    SessionUpdateEvent,
};
use crate::config::{
    DiscoveredModel, ModelsCache, PluginConfig, ToolMode, default_fallback_models,
    to_omp_model_json,
};
use crate::mcp::bridge::{
    OmpToolDef, SessionBridge, fingerprint_tools, omp_tool_result_to_mcp,
};
use crate::mcp::server::LoopbackMcpServer;
use crate::permissions::{
    OMP_MCP_SERVER_NAME, PermissionDecision, evaluate_permission, permission_cancelled_json,
    permission_response_json,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Notify, RwLock, mpsc, oneshot};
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
    #[serde(default)]
    pub tools: Vec<OmpToolDef>,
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct HostPermissionPrompt {
    pub permission_id: String,
    pub title: String,
    pub tool_name: String,
    pub summary: String,
}

pub struct HostPermissionBroker {
    outbound_tx: mpsc::UnboundedSender<Value>,
    pending: Mutex<HashMap<String, oneshot::Sender<bool>>>,
}

impl HostPermissionBroker {
    pub fn new(outbound_tx: mpsc::UnboundedSender<Value>) -> Arc<Self> {
        Arc::new(Self {
            outbound_tx,
            pending: Mutex::new(HashMap::new()),
        })
    }

    pub async fn ask(&self, title: String, tool_name: String, summary: String) -> bool {
        let permission_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(permission_id.clone(), tx);

        let msg = json!({
            "event": "permission_request",
            "permissionId": permission_id,
            "title": title,
            "toolName": tool_name,
            "summary": summary
        });
        if self.outbound_tx.send(msg).is_err() {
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
}

struct InFlightPrompt {
    updates_rx: mpsc::UnboundedReceiver<SessionUpdateEvent>,
    done_rx: oneshot::Receiver<Result<PromptResult, String>>,
    latest_usage: AcpUsage,
    _task: tokio::task::JoinHandle<()>,
}

struct ManagedSession {
    acp_session_id: String,
    cwd: PathBuf,
    bridge: Option<Arc<SessionBridge>>,
    tool_fingerprint: String,
    system_prompt_hash: u64,
    tool_mode: ToolMode,
    current_model: Option<String>,
    current_effort: Option<String>,
    synced_msg_count: usize,
    last_synced_hash: u64,
    in_flight: Option<InFlightPrompt>,
}

pub struct Runtime {
    pub config: Arc<RwLock<PluginConfig>>,
    acp: Mutex<Option<Arc<AcpClient>>>,
    mcp_server: Arc<LoopbackMcpServer>,
    sessions: Mutex<HashMap<String, Arc<Mutex<ManagedSession>>>>,
    active_turns: Mutex<HashMap<String, Arc<Notify>>>,
    models_cache: RwLock<Vec<DiscoveredModel>>,
    permission_broker: Arc<HostPermissionBroker>,
    outbound_tx: mpsc::UnboundedSender<Value>,
}

impl Runtime {
    pub async fn new(
        config: PluginConfig,
        outbound_tx: mpsc::UnboundedSender<Value>,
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
            mcp_server,
            sessions: Mutex::new(HashMap::new()),
            active_turns: Mutex::new(HashMap::new()),
            models_cache: RwLock::new(initial_models),
            permission_broker,
            outbound_tx,
        }))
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

    pub async fn ensure_acp(&self) -> Result<Arc<AcpClient>> {
        let mut guard = self.acp.lock().await;
        if let Some(ref client) = *guard {
            if client.is_alive().await {
                return Ok(Arc::clone(client));
            }
            warn!("existing agy acp process is no longer alive; reconnecting");
        }

        let cfg_snapshot = self.config.read().await.clone();
        let cfg_arc = Arc::clone(&self.config);
        let broker = Arc::clone(&self.permission_broker);

        let handler: crate::acp::rpc::IncomingRequestHandler = Arc::new(move |method, params| {
            let cfg_arc = Arc::clone(&cfg_arc);
            let broker = Arc::clone(&broker);
            Box::pin(async move {
                if method != "session/request_permission" {
                    return Err(JsonRpcError {
                        code: -32601,
                        message: format!("Unsupported client method: {method}"),
                        data: None,
                    });
                }
                let parsed: PermissionRequestParams =
                    serde_json::from_value(params).map_err(|e| JsonRpcError {
                        code: -32602,
                        message: format!("Invalid permission request: {e}"),
                        data: None,
                    })?;

                let (tool_mode, perm_mode) = {
                    let c = cfg_arc.read().await;
                    (c.tool_mode, c.permission_mode)
                };

                match evaluate_permission(&parsed, tool_mode, perm_mode, true) {
                    PermissionDecision::Allow(opt_id) => Ok(permission_response_json(&opt_id)),
                    PermissionDecision::Deny(opt_id) => Ok(permission_response_json(&opt_id)),
                    PermissionDecision::AskHost {
                        title,
                        tool_name,
                        summary,
                        allow_option_id,
                        deny_option_id,
                    } => {
                        let allowed = broker.ask(title, tool_name, summary).await;
                        if allowed {
                            Ok(permission_response_json(&allow_option_id))
                        } else if !deny_option_id.is_empty() {
                            Ok(permission_response_json(&deny_option_id))
                        } else {
                            Ok(permission_cancelled_json())
                        }
                    }
                }
            })
        });

        let client = AcpClient::connect(&cfg_snapshot, Some(handler)).await?;
        *guard = Some(Arc::clone(&client));
        Ok(client)
    }

    pub async fn refresh_models(&self, cwd: &Path) -> Result<ModelsCache> {
        let client = self.ensure_acp().await?;
        let cache = client.discover_models(cwd).await?;
        if !cache.models.is_empty() {
            let _ = cache.save();
            *self.models_cache.write().await = cache.models.clone();
        }
        Ok(cache)
    }

    pub async fn cancel_turn(&self, turn_id: &str) {
        if let Some(notify) = self.active_turns.lock().await.get(turn_id).cloned() {
            notify.notify_waiters();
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
        if let Ok(client) = self.ensure_acp().await {
            let _ = client.session_cancel(&sess.acp_session_id);
            let _ = client.session_close(&sess.acp_session_id).await;
        }
    }

    pub async fn shutdown(&self) {
        let all: Vec<Arc<Mutex<ManagedSession>>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        let acp_opt = self.acp.lock().await.take();
        for s_arc in all {
            let mut sess = s_arc.lock().await;
            if let Some(ref bridge) = sess.bridge {
                self.mcp_server.unregister(&bridge.bridge_id).await;
            }
            sess.in_flight.take();
            if let Some(ref acp) = acp_opt {
                let _ = acp.session_cancel(&sess.acp_session_id);
                let _ = acp.session_close(&sess.acp_session_id).await;
            }
        }
        if let Some(acp) = acp_opt {
            acp.shutdown().await;
        }
    }

    pub async fn active_session_count(&self) -> usize {
        self.sessions.lock().await.len()
    }

    pub fn emit_turn_event(&self, event: TurnStreamEvent) {
        let _ = self.outbound_tx.send(json!({
            "event": "turn_event",
            "payload": event
        }));
    }

    pub async fn run_turn(self: Arc<Self>, req: TurnRequest) {
        let turn_id = req.turn_id.clone();
        let cancel_notify = Arc::new(Notify::new());
        self.active_turns
            .lock()
            .await
            .insert(turn_id.clone(), Arc::clone(&cancel_notify));

        let res = self.run_turn_inner(req, Arc::clone(&cancel_notify)).await;

        self.active_turns.lock().await.remove(&turn_id);

        if let Err(err) = res {
            self.emit_turn_event(TurnStreamEvent::Error {
                turn_id,
                message: format!("{err:#}"),
                aborted: false,
            });
        }
    }

    async fn run_turn_inner(&self, req: TurnRequest, cancel_notify: Arc<Notify>) -> Result<()> {
        let client = self.ensure_acp().await?;
        let cfg = self.config.read().await.clone();

        let cwd = req
            .cwd
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let sys_prompt_text = extract_system_prompt_text(req.system_prompt.as_ref())
            .map(|text| sanitize_system_prompt_for_agy(text.trim()));
        let tool_fp = fingerprint_tools(&req.tools);
        let sys_hash = hash_str(sys_prompt_text.as_deref().unwrap_or(""));

        // Lock per-session mutex so parallel OMP subagents never block each other.
        let sess_arc = {
            let map = self.sessions.lock().await;
            map.get(&req.session_id).cloned()
        };

        // Check if we can reuse or resume an existing session
        let mut need_new_session = true;
        if let Some(ref existing_arc) = sess_arc {
            let existing = existing_arc.lock().await;
            let same_env = existing.cwd == cwd
                && existing.tool_mode == cfg.tool_mode
                && existing.tool_fingerprint == tool_fp
                && existing.system_prompt_hash == sys_hash;
            let prefix_matches = existing.synced_msg_count <= req.messages.len()
                && hash_message_prefix(&req.messages, existing.synced_msg_count)
                    == existing.last_synced_hash;
            if same_env && prefix_matches {
                need_new_session = false;
            }
        }

        let sess_arc = if need_new_session {
            // Tear down old session cleanly if one existed
            if let Some(old_arc) = self.sessions.lock().await.remove(&req.session_id) {
                let mut old = old_arc.lock().await;
                if let Some(ref bridge) = old.bridge {
                    self.mcp_server.unregister(&bridge.bridge_id).await;
                }
                old.in_flight.take();
                let _ = client.session_cancel(&old.acp_session_id);
                let _ = client.session_close(&old.acp_session_id).await;
            }

            let (bridge_opt, mcp_servers, omp_to_mcp) =
                if cfg.tool_mode == ToolMode::Bridged && !req.tools.is_empty() {
                    let bridge = SessionBridge::new(&req.tools);
                    self.mcp_server.register(Arc::clone(&bridge)).await;
                    let url = self.mcp_server.url_for(&bridge.bridge_id);
                    let map = bridge.omp_to_mcp_map().await;
                    let server = McpHttpServer::new(OMP_MCP_SERVER_NAME, url, &bridge.bearer_token);
                    (Some(bridge), vec![server], map)
                } else {
                    (None, vec![], HashMap::new())
                };

            let sys_append = build_system_prompt_append(
                sys_prompt_text.as_deref(),
                cfg.tool_mode,
                &req.tools,
                &omp_to_mcp,
            );

            let created = client
                .session_new(&cwd, mcp_servers, Some(&sys_append))
                .await
                .context("failed to create ACP session")?;

            let managed = Arc::new(Mutex::new(ManagedSession {
                acp_session_id: created.session_id,
                cwd,
                bridge: bridge_opt,
                tool_fingerprint: tool_fp,
                system_prompt_hash: sys_hash,
                tool_mode: cfg.tool_mode,
                current_model: None,
                current_effort: None,
                synced_msg_count: 0,
                last_synced_hash: hash_message_prefix(&[], 0),
                in_flight: None,
            }));

            self.sessions
                .lock()
                .await
                .insert(req.session_id.clone(), Arc::clone(&managed));
            managed
        } else {
            sess_arc.unwrap()
        };

        let mut sess = sess_arc.lock().await;

        // 1. Check if we are resuming an in-flight ACP prompt with OMP tool results!
        let mut resumed_in_flight = false;
        if sess.in_flight.is_some() {
            if let Some(ref bridge) = sess.bridge {
                let new_msgs = if sess.synced_msg_count <= req.messages.len() {
                    &req.messages[sess.synced_msg_count..]
                } else {
                    &[]
                };
                let mut matched_any = false;
                for m in new_msgs {
                    if m.get("role").and_then(|v| v.as_str()) == Some("toolResult") {
                        if let Some(tc_id) = m.get("toolCallId").and_then(|v| v.as_str()) {
                            if bridge.has_pending_call_id(tc_id).await {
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
                                bridge.resolve_tool_result(tc_id, mcp_res).await;
                                matched_any = true;
                            }
                        }
                    }
                }

                if matched_any {
                    resumed_in_flight = true;
                    sess.synced_msg_count = req.messages.len();
                    sess.last_synced_hash = hash_message_prefix(&req.messages, req.messages.len());
                } else {
                    // User interrupted/rewound/sent a non-toolResult message while a prompt was paused:
                    // cancel old in-flight prompt cleanly before starting a new one!
                    debug!("cancelling stale in-flight ACP prompt before starting fresh turn");
                    let _ = client.session_cancel(&sess.acp_session_id);
                    bridge
                        .fail_all_pending("Previous tool turn cancelled by new user input")
                        .await;
                    sess.in_flight.take();
                }
            }
        }

        // 2. If not resuming an in-flight prompt, sync model/effort & dispatch a new `session/prompt`!
        if !resumed_in_flight {
            let desired_effort = self
                .resolve_effort(&req.model_id, req.reasoning.as_deref(), req.disable_reasoning)
                .await;

            if sess.current_model.as_deref() != Some(req.model_id.as_str()) {
                let _ = client
                    .session_set_config_option(&sess.acp_session_id, "model", &req.model_id)
                    .await;
                sess.current_model = Some(req.model_id.clone());
            }
            if let Some(ref eff) = desired_effort {
                if sess.current_effort.as_deref() != Some(eff.as_str()) {
                    let _ = client
                        .session_set_config_option(&sess.acp_session_id, "thought_level", eff)
                        .await;
                    sess.current_effort = Some(eff.clone());
                }
            }

            let prompt_blocks = build_prompt_blocks(&req.messages, sess.synced_msg_count);
            sess.synced_msg_count = req.messages.len();
            sess.last_synced_hash = hash_message_prefix(&req.messages, req.messages.len());

            // Subscribe BEFORE firing `session/prompt` so zero updates can be missed!
            let mut broadcast_rx = client.subscribe_updates();
            let (updates_tx, updates_rx) = mpsc::unbounded_channel();
            let (done_tx, done_rx) = oneshot::channel();
            let sid_clone = sess.acp_session_id.clone();
            let client_clone = Arc::clone(&client);

            let task = tokio::spawn(async move {
                let (stop_fwd_tx, mut stop_fwd_rx) = oneshot::channel::<()>();
                let fwd_sid = sid_clone.clone();
                let fwd_tx = updates_tx.clone();
                let fwd_task = tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = &mut stop_fwd_rx => {
                                while let Ok(notif) = broadcast_rx.try_recv() {
                                    if let Some(ev) = decode_update(&notif) {
                                        if session_id_of(&ev) == fwd_sid {
                                            let _ = fwd_tx.send(ev);
                                        }
                                    }
                                }
                                break;
                            }
                            recv = broadcast_rx.recv() => {
                                match recv {
                                    Ok(notif) => {
                                        if let Some(ev) = decode_update(&notif) {
                                            if session_id_of(&ev) == fwd_sid {
                                                let _ = fwd_tx.send(ev);
                                            }
                                        }
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                }
                            }
                        }
                    }
                });

                let res = client_clone
                    .session_prompt(&sid_clone, prompt_blocks)
                    .await
                    .map_err(|e| format!("{e:#}"));

                let _ = stop_fwd_tx.send(());
                let _ = fwd_task.await;
                let _ = done_tx.send(res);
            });

            sess.in_flight = Some(InFlightPrompt {
                updates_rx,
                done_rx,
                latest_usage: AcpUsage::default(),
                _task: task,
            });
        }

        // 3. Drive the active turn until either:
        //    - One or more bridged OMP tool calls arrive -> emit ToolCall(s) + Done("toolUse"), keeping `in_flight` alive
        //    - ACP `session/prompt` finishes -> drain updates + emit Done(stopReason)
        //    - OMP aborts -> send `session/cancel`, fail pending calls, emit Error(aborted=true)
        let coalesce = Duration::from_millis(cfg.batch_coalesce_ms.clamp(10, 500));
        self.drive_in_flight(&client, &mut sess, &req.turn_id, coalesce, cancel_notify)
            .await;

        Ok(())
    }

    async fn drive_in_flight(
        &self,
        client: &Arc<AcpClient>,
        sess: &mut ManagedSession,
        turn_id: &str,
        coalesce: Duration,
        cancel_notify: Arc<Notify>,
    ) {
        let bridge_opt = sess.bridge.clone();

        // If a straggler tool call from a previous parallel batch is ALREADY parked un-emitted,
        // coalesce briefly and emit it immediately!
        if let Some(ref bridge) = bridge_opt {
            if bridge.has_unemitted_calls().await {
                if let Some(ref mut inflight) = sess.in_flight {
                    self.drain_updates_during_window(inflight, turn_id, coalesce)
                        .await;
                }
                let batch = bridge.take_unemitted_calls().await;
                if !batch.is_empty() {
                    let usage = sess
                        .in_flight
                        .as_ref()
                        .map(|f| f.latest_usage.clone())
                        .unwrap_or_default();
                    self.emit_tool_batch(turn_id, batch, usage);
                    return;
                }
            }
        }

        let Some(mut inflight) = sess.in_flight.take() else {
            self.emit_turn_event(TurnStreamEvent::Error {
                turn_id: turn_id.to_string(),
                message: "No active ACP prompt in flight".to_string(),
                aborted: false,
            });
            return;
        };

        let mut updates_closed = false;

        loop {
            // Race-free check BEFORE entering select! so a tool call arriving during another branch
            // can never miss a wakeup.
            if let Some(ref bridge) = bridge_opt {
                if bridge.has_unemitted_calls().await {
                    self.drain_updates_during_window(&mut inflight, turn_id, coalesce)
                        .await;
                    let batch = bridge.take_unemitted_calls().await;
                    if !batch.is_empty() {
                        let usage = inflight.latest_usage.clone();
                        sess.in_flight = Some(inflight);
                        self.emit_tool_batch(turn_id, batch, usage);
                        return;
                    }
                }
            }

            let bridge_notify = bridge_opt.as_ref().map(|b| Arc::clone(&b.call_notify));
            tokio::select! {
                biased;

                _ = cancel_notify.notified() => {
                    let _ = client.session_cancel(&sess.acp_session_id);
                    if let Some(ref bridge) = bridge_opt {
                        bridge.fail_all_pending("Cancelled by user").await;
                    }
                    self.emit_turn_event(TurnStreamEvent::Error {
                        turn_id: turn_id.to_string(),
                        message: "Aborted".to_string(),
                        aborted: true,
                    });
                    return;
                }

                maybe_ev = inflight.updates_rx.recv(), if !updates_closed => {
                    match maybe_ev {
                        Some(ev) => self.handle_session_update(&mut inflight, turn_id, ev),
                        None => updates_closed = true,
                    }
                }

                _ = async {
                    match bridge_notify {
                        Some(n) => n.notified().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if let Some(ref bridge) = bridge_opt {
                        if bridge.has_unemitted_calls().await {
                            // Short coalesce window so parallel sibling MCP tool calls land in the same batch
                            self.drain_updates_during_window(&mut inflight, turn_id, coalesce).await;
                            let batch = bridge.take_unemitted_calls().await;
                            if !batch.is_empty() {
                                let usage = inflight.latest_usage.clone();
                                // Keep `inflight` alive on the session for the resumption turn!
                                sess.in_flight = Some(inflight);
                                self.emit_tool_batch(turn_id, batch, usage);
                                return;
                            }
                        }
                    }
                }

                done_res = &mut inflight.done_rx => {
                    // Drain any remaining buffered session/update events before completing
                    while let Ok(ev) = inflight.updates_rx.try_recv() {
                        self.handle_session_update(&mut inflight, turn_id, ev);
                    }
                    match done_res {
                        Ok(Ok(prompt_res)) => {
                            let usage = prompt_res.usage.unwrap_or(inflight.latest_usage);
                            let stop_reason = map_acp_stop_reason(&prompt_res.stop_reason);
                            self.emit_turn_event(TurnStreamEvent::Done {
                                turn_id: turn_id.to_string(),
                                stop_reason: stop_reason.to_string(),
                                usage,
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
                    return;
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
            match tokio::time::timeout(rem, inflight.updates_rx.recv()).await {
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
                    inflight.latest_usage = u.clone();
                    self.emit_turn_event(TurnStreamEvent::Usage {
                        turn_id: turn_id.to_string(),
                        usage: u,
                    });
                }
            }
            _ => {}
        }
    }

    fn emit_tool_batch(
        &self,
        turn_id: &str,
        batch: Vec<crate::mcp::bridge::EmittedToolCall>,
        usage: AcpUsage,
    ) {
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

    async fn resolve_effort(
        &self,
        model_id: &str,
        requested: Option<&str>,
        disable_reasoning: bool,
    ) -> Option<String> {
        let models = self.models_cache.read().await;
        let model = models.iter().find(|m| m.id == model_id);
        let supported = model.map(|m| m.efforts.as_slice()).unwrap_or(&[]);
        if supported.is_empty() {
            return None;
        }
        if disable_reasoning {
            return Some(supported[0].clone());
        }
        let req = match requested {
            Some(r) if !r.trim().is_empty() => r.trim().to_ascii_lowercase(),
            _ => {
                return model
                    .and_then(|m| m.default_effort.clone())
                    .or_else(|| supported.last().cloned());
            }
        };

        // Direct match
        if let Some(exact) = supported.iter().find(|e| *e == &req) {
            return Some(exact.clone());
        }
        // Clamp OMP effort names ("off", "minimal", "max") to valid Antigravity effort levels
        match req.as_str() {
            "off" | "none" | "minimal" => Some(supported[0].clone()),
            "xhigh" | "max" => supported
                .iter()
                .find(|e| *e == "xhigh")
                .or_else(|| supported.iter().find(|e| *e == "high"))
                .or_else(|| supported.last())
                .cloned(),
            _ => supported
                .iter()
                .find(|e| *e == "high")
                .or_else(|| supported.last())
                .cloned(),
        }
    }
}

fn session_id_of(ev: &SessionUpdateEvent) -> &str {
    match ev {
        SessionUpdateEvent::AgentMessageChunk { session_id, .. }
        | SessionUpdateEvent::AgentThoughtChunk { session_id, .. }
        | SessionUpdateEvent::ToolCall { session_id, .. }
        | SessionUpdateEvent::ToolCallUpdate { session_id, .. }
        | SessionUpdateEvent::UsageUpdate { session_id, .. }
        | SessionUpdateEvent::ConfigOptionUpdate { session_id, .. }
        | SessionUpdateEvent::Other { session_id, .. } => session_id,
    }
}

fn map_acp_stop_reason(raw: &str) -> &'static str {
    match raw {
        "max_tokens" => "length",
        "cancelled" => "aborted",
        _ => "stop",
    }
}

fn extract_system_prompt_text(val: Option<&Value>) -> Option<String> {
    let val = val?;
    match val {
        Value::String(s) => {
            if s.trim().is_empty() {
                None
            } else {
                Some(s.clone())
            }
        }
        Value::Array(arr) => {
            let mut parts = Vec::new();
            for item in arr {
                if let Some(s) = item.as_str() {
                    if !s.trim().is_empty() {
                        parts.push(s.to_string());
                    }
                } else if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                    if !t.trim().is_empty() {
                        parts.push(t.to_string());
                    }
                }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n\n"))
            }
        }
        Value::Object(obj) => obj
            .get("text")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        _ => None,
    }
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn hash_message_prefix(messages: &[Value], count: usize) -> u64 {
    let mut h = DefaultHasher::new();
    count.hash(&mut h);
    for m in messages.iter().take(count) {
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
        role.hash(&mut h);
        // Hash compact JSON of content + toolCallId for fast divergence detection
        if let Some(tc_id) = m.get("toolCallId").and_then(|v| v.as_str()) {
            tc_id.hash(&mut h);
        }
        if let Some(content) = m.get("content") {
            content.to_string().hash(&mut h);
        }
    }
    h.finish()
}

/// Google Cloud Code's consumer OAuth endpoint rejects requests whose appended system
/// prompt contains OMP's default identity phrasing with HTTP 429 RESOURCE_EXHAUSTED,
/// and `agy acp` retries that 429 indefinitely without emitting an ACP error. Rewrite
/// only that phrase to an equivalent wording before forwarding the prompt.
const BLOCKED_OMP_IDENTITY: &str = "omp's trusted coding assistant";
const SAFE_OMP_IDENTITY: &str = "the trusted coding assistant for omp";

fn sanitize_system_prompt_for_agy(prompt: &str) -> String {
    let lower = prompt.to_ascii_lowercase();
    let mut out = String::with_capacity(prompt.len());
    let mut last = 0;
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find(BLOCKED_OMP_IDENTITY) {
        let idx = search_from + rel;
        out.push_str(&prompt[last..idx]);
        out.push_str(SAFE_OMP_IDENTITY);
        last = idx + BLOCKED_OMP_IDENTITY.len();
        search_from = last;
    }
    out.push_str(&prompt[last..]);
    out
}

fn build_system_prompt_append(
    omp_system_prompt: Option<&str>,
    tool_mode: ToolMode,
    tools: &[OmpToolDef],
    omp_to_mcp: &HashMap<String, String>,
) -> String {
    let mut out = String::new();
    if let Some(sp) = omp_system_prompt {
        if !sp.trim().is_empty() {
            out.push_str(sp.trim());
            out.push_str("\n\n");
        }
    }

    match tool_mode {
        ToolMode::Bridged => {
            if tools.is_empty() {
                out.push_str(
                    "[OMP Host Directives]\n\
                     No tools are enabled for this turn. Respond directly with text only and do not call any tools.\n",
                );
            } else {
                out.push_str(
                    "[OMP Host Tool Bridge Directives]\n\
                     You are running inside Oh-My-Pi (OMP). ALL workspace actions (reading files, editing/writing files, \
                     running shell commands, searching, LSP, AST edits, debugging, subagents, todos, web search, memory, \
                     and extension tools) MUST be performed exclusively via the bridged MCP tools from server `omp` \
                     listed below. Do NOT invoke built-in Antigravity file, search, or shell tools because they are \
                     disabled by the host.\n\
                     Available OMP bridged tools (OMP name -> MCP tool name on server `omp`):\n",
                );
                let mut pairs: Vec<(&String, &String)> = omp_to_mcp.iter().collect();
                pairs.sort_by_key(|(omp_name, _)| *omp_name);
                for (omp_name, mcp_name) in pairs {
                    out.push_str(&format!("- `{omp_name}` -> `{mcp_name}`\n"));
                }
            }
        }
        ToolMode::NativeAcp => {
            out.push_str(
                "[OMP Host Directives]\n\
                 Running in native-acp tool mode inside Oh-My-Pi (OMP).\n",
            );
        }
    }
    out
}

/// Build ACP `session/prompt` content blocks from OMP `context.messages`.
/// - When `synced_count == 0` and there is prior conversation history (e.g. after `/compact`, `/rewind`,
///   or switching from another provider mid-conversation), serializes prior turns cleanly before the
///   latest user message.
/// - When continuing an already-synced ACP session (`synced_count > 0`), sends only the new unsynced
///   message(s), keeping Antigravity's KV prompt cache intact.
pub fn build_prompt_blocks(messages: &[Value], synced_count: usize) -> Vec<Value> {
    let unsynced = if synced_count < messages.len() {
        &messages[synced_count..]
    } else {
        &[]
    };

    let mut blocks = Vec::new();

    if synced_count == 0 && unsynced.len() > 1 {
        let mut transcript = String::from("<omp_conversation_history>\n");
        for m in &unsynced[..unsynced.len() - 1] {
            append_transcript_message(&mut transcript, m);
        }
        transcript.push_str("</omp_conversation_history>\n\nContinue from the latest message below:");
        blocks.push(json!({ "type": "text", "text": transcript }));
        if let Some(last) = unsynced.last() {
            append_message_as_acp_blocks(&mut blocks, last);
        }
    } else {
        for m in unsynced {
            append_message_as_acp_blocks(&mut blocks, m);
        }
    }

    if blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": "Continue." }));
    }
    blocks
}

fn append_message_as_acp_blocks(blocks: &mut Vec<Value>, msg: &Value) {
    let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
    let content = msg.get("content");

    match content {
        Some(Value::String(s)) => {
            if !s.is_empty() {
                blocks.push(json!({ "type": "text", "text": s }));
            }
        }
        Some(Value::Array(arr)) => {
            for item in arr {
                let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match kind {
                    "text" => {
                        if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                            if !t.is_empty() {
                                blocks.push(json!({ "type": "text", "text": t }));
                            }
                        }
                    }
                    "image" => {
                        let data = item.get("data").and_then(|v| v.as_str()).unwrap_or("");
                        let mime = item
                            .get("mimeType")
                            .or_else(|| item.get("mime_type"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("image/png");
                        if !data.is_empty() {
                            blocks.push(json!({
                                "type": "image",
                                "data": data,
                                "mimeType": mime
                            }));
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {
            if role == "toolResult" {
                let mut s = String::new();
                append_transcript_message(&mut s, msg);
                if !s.is_empty() {
                    blocks.push(json!({ "type": "text", "text": s }));
                }
            }
        }
    }
}

fn append_transcript_message(out: &mut String, msg: &Value) {
    let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("unknown");
    match role {
        "user" => {
            out.push_str("[user]\n");
            append_text_extract(out, msg.get("content"));
            out.push('\n');
        }
        "assistant" => {
            out.push_str("[assistant]\n");
            if let Some(Value::Array(arr)) = msg.get("content") {
                for item in arr {
                    match item.get("type").and_then(|v| v.as_str()) {
                        Some("text") => {
                            if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                                out.push_str(t);
                                out.push('\n');
                            }
                        }
                        Some("toolCall") => {
                            let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                            let args = item.get("arguments").cloned().unwrap_or(Value::Null);
                            out.push_str(&format!("[called tool `{name}` with {args}]\n"));
                        }
                        _ => {}
                    }
                }
            }
        }
        "toolResult" => {
            let name = msg
                .get("toolName")
                .and_then(|v| v.as_str())
                .unwrap_or("tool");
            out.push_str(&format!("[toolResult `{name}`]\n"));
            append_text_extract(out, msg.get("content"));
            out.push('\n');
        }
        _ => {}
    }
}

fn append_text_extract(out: &mut String, content: Option<&Value>) {
    match content {
        Some(Value::String(s)) => out.push_str(s),
        Some(Value::Array(arr)) => {
            for item in arr {
                if item.get("type").and_then(|v| v.as_str()) == Some("text") {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        out.push_str(t);
                        out.push('\n');
                    }
                } else if item.get("type").and_then(|v| v.as_str()) == Some("image") {
                    out.push_str("[image attachment]\n");
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_prompt_rewrites_blocked_omp_identity_phrase() {
        let prompt = "You are OMP's trusted coding assistant.\n\n# Engineering\nKeep these rules.";
        let sanitized = sanitize_system_prompt_for_agy(prompt.trim());
        let append = build_system_prompt_append(Some(&sanitized), ToolMode::Bridged, &[], &HashMap::new());

        assert!(!append.to_ascii_lowercase().contains(BLOCKED_OMP_IDENTITY));
        assert!(append.starts_with("You are the trusted coding assistant for omp."));
        assert!(append.contains("Keep these rules."));
        assert!(append.contains("No tools are enabled"));
    }

    #[test]
    fn system_prompt_without_blocked_phrase_is_unchanged() {
        let prompt = "You are a helpful coding assistant.";
        let sanitized = sanitize_system_prompt_for_agy(prompt.trim());
        let append = build_system_prompt_append(Some(&sanitized), ToolMode::NativeAcp, &[], &HashMap::new());

        assert_eq!(sanitized, prompt);
        assert!(append.starts_with("You are a helpful coding assistant.\n\n"));
    }

    #[test]
    fn prompt_blocks_preserve_images_and_history_serialization() {
        let msgs = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "first question"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "first answer"}]}),
            json!({"role": "user", "content": [
                {"type": "text", "text": "inspect this"},
                {"type": "image", "data": "AAAA", "mimeType": "image/png"}
            ]}),
        ];

        // Fresh session with history -> transcript block + latest text + image
        let fresh = build_prompt_blocks(&msgs, 0);
        assert_eq!(fresh.len(), 3);
        assert!(fresh[0]["text"].as_str().unwrap().contains("first question"));
        assert_eq!(fresh[1]["text"], "inspect this");
        assert_eq!(fresh[2]["type"], "image");
        assert_eq!(fresh[2]["data"], "AAAA");

        // Continuing synced session -> only latest user message
        let cont = build_prompt_blocks(&msgs, 2);
        assert_eq!(cont.len(), 2);
        assert_eq!(cont[0]["text"], "inspect this");
        assert_eq!(cont[1]["type"], "image");
    }
}
