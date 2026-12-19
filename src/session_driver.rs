use crate::account_pool::AccountPool;
use crate::accounts::classify_failover_error;
use crate::acp::client::{AcpBackend, PromptStream};
use crate::acp::protocol::{AcpToolCallInfo, AcpUsage, McpHttpServer, SessionUpdateEvent};
use crate::config::{PluginConfig, ToolMode};
use crate::mcp::bridge::{
    EmittedToolCall, OmpToolDef, SessionBridge, fingerprint_tools, omp_tool_result_to_mcp,
};
use crate::mcp::server::LoopbackMcpServer;
use crate::models::{DiscoveredModel, resolve_effort};
use crate::permissions::{OMP_MCP_SERVER_NAME, is_bridged_omp_server_name};
use crate::runtime::{OutboundEvent, TurnRequest, TurnStreamEvent};
use crate::sync::{
    ConversationSync, UsageTracker, build_system_prompt_append, extract_system_prompt_text,
    hash_str, sanitize_system_prompt_for_agy,
};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock, mpsc, watch};
use tracing::{debug, warn};

const CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
const CANCELLING_RETRY_BACKOFF_MS: &[u64] = &[50, 100, 200, 400, 800, 1000, 1000, 1500];
const ADAPTIVE_COALESCE_TAIL_MS: u64 = 8;

pub(crate) struct InFlightPrompt {
    stream: PromptStream,
    usage: UsageTracker,
}

#[derive(Clone)]
pub(crate) struct CachedTurnInputs {
    pub(crate) tools: Arc<Vec<OmpToolDef>>,
    pub(crate) tool_fingerprint: u64,
    pub(crate) system_prompt: Option<Arc<str>>,
    pub(crate) system_prompt_hash: u64,
}

impl Default for CachedTurnInputs {
    fn default() -> Self {
        let empty_tools: Arc<Vec<OmpToolDef>> = Arc::new(Vec::new());
        Self {
            tool_fingerprint: fingerprint_tools(&empty_tools),
            tools: empty_tools,
            system_prompt: None,
            system_prompt_hash: hash_str(""),
        }
    }
}

pub(crate) struct ManagedSession {
    pub(crate) account_id: String,
    pub(crate) acp_session_id: String,
    pub(crate) cwd: PathBuf,
    pub(crate) bridge: Option<Arc<SessionBridge>>,
    pub(crate) cached_inputs: CachedTurnInputs,
    pub(crate) tool_mode: ToolMode,
    pub(crate) current_model: Option<String>,
    pub(crate) current_effort: Option<String>,
    pub(crate) sync: ConversationSync,
    pub(crate) in_flight: Option<InFlightPrompt>,
    pub(crate) cancelling_prompt: Option<PromptStream>,
}

impl ManagedSession {
    /// Unified teardown used by every session-lifecycle exit (replacement, close, backend reset,
    /// shutdown, stall/cancel escalation).
    pub(crate) async fn teardown(
        &mut self,
        mcp_server: &LoopbackMcpServer,
        backend: Option<(&str, &dyn AcpBackend)>,
    ) {
        unregister_bridge(mcp_server, self.bridge.as_deref(), "ACP session closed").await;
        self.in_flight.take();
        self.cancelling_prompt.take();
        if let Some((acct_id, b)) = backend
            && acct_id == self.account_id
        {
            let _ = b.session_cancel(&self.acp_session_id);
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                b.session_close(&self.acp_session_id),
            )
            .await;
        }
    }
}

pub(crate) enum TurnOutcome {
    Completed,
    PausedForTools,
    Aborted,
}

pub(crate) enum AttemptOutcome {
    Turn(TurnOutcome),
    Failed {
        message: String,
        emitted_any_content: bool,
    },
    Stalled {
        emitted_visible_text: bool,
        idle_secs: u64,
    },
}

enum CancelSettleOutcome {
    Settled,
    Aborted,
    TimedOut,
}

#[derive(Default, Clone, Copy)]
struct UpdateEmission {
    any_content: bool,
    visible_text: bool,
}

impl UpdateEmission {
    fn merge(&mut self, other: Self) {
        self.any_content |= other.any_content;
        self.visible_text |= other.visible_text;
    }
}

pub(crate) type SessionDeltaCache = HashMap<String, CachedTurnInputs>;

pub(crate) struct SessionDriver {
    sessions: Mutex<HashMap<String, Arc<Mutex<ManagedSession>>>>,
    session_delta_cache: Mutex<SessionDeltaCache>,
    active_turns: Mutex<HashMap<String, watch::Sender<bool>>>,
    mcp_server: Arc<LoopbackMcpServer>,
    outbound_tx: mpsc::UnboundedSender<OutboundEvent>,
    #[cfg(test)]
    idle_stall_timeout_override: std::sync::Mutex<Option<Option<Duration>>>,
}

impl SessionDriver {
    pub(crate) fn new(
        mcp_server: Arc<LoopbackMcpServer>,
        outbound_tx: mpsc::UnboundedSender<OutboundEvent>,
    ) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            session_delta_cache: Mutex::new(HashMap::new()),
            active_turns: Mutex::new(HashMap::new()),
            mcp_server,
            outbound_tx,
            #[cfg(test)]
            idle_stall_timeout_override: std::sync::Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_idle_stall_timeout_for_test(&self, timeout: Option<Duration>) {
        *self.idle_stall_timeout_override.lock().unwrap() = Some(timeout);
    }

    #[cfg(test)]
    pub(crate) async fn has_active_turn(&self, turn_id: &str) -> bool {
        self.active_turns.lock().await.contains_key(turn_id)
    }

    pub(crate) fn set_tool_timeout_secs(&self, secs: u64) {
        self.mcp_server.set_tool_timeout_secs(secs);
    }

    pub(crate) async fn active_session_count(&self) -> usize {
        self.sessions.lock().await.len()
    }

    pub(crate) async fn clear_delta_cache(&self) {
        self.session_delta_cache.lock().await.clear();
    }

    pub(crate) async fn register_turn(&self, turn_id: &str) -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        self.active_turns
            .lock()
            .await
            .insert(turn_id.to_string(), tx);
        rx
    }

    pub(crate) async fn unregister_turn(&self, turn_id: &str) {
        self.active_turns.lock().await.remove(turn_id);
    }

    pub(crate) async fn cancel_turn(&self, turn_id: &str) {
        if let Some(tx) = self.active_turns.lock().await.get(turn_id) {
            let _ = tx.send(true);
        }
    }

    pub(crate) async fn cancel_all_turns(&self) {
        let map = self.active_turns.lock().await;
        for tx in map.values() {
            let _ = tx.send(true);
        }
    }

    pub(crate) async fn teardown_all_sessions(&self, backend: Option<(&str, &dyn AcpBackend)>) {
        let drained: Vec<Arc<Mutex<ManagedSession>>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for s_arc in drained {
            let mut sess = s_arc.lock().await;
            sess.teardown(&self.mcp_server, backend).await;
        }
    }

    pub(crate) async fn teardown_sessions_for_account(
        &self,
        account_id: &str,
        backend: Option<(&str, &dyn AcpBackend)>,
    ) {
        let entries: Vec<(String, Arc<Mutex<ManagedSession>>)> = {
            let map = self.sessions.lock().await;
            map.iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        for (sid, s_arc) in entries {
            let mut sess = s_arc.lock().await;
            if sess.account_id == account_id {
                sess.teardown(&self.mcp_server, backend).await;
                drop(sess);
                self.remove_session_if_same(&sid, &s_arc).await;
            }
        }
    }

    async fn remove_session_if_same(
        &self,
        omp_session_id: &str,
        target: &Arc<Mutex<ManagedSession>>,
    ) {
        let mut map = self.sessions.lock().await;
        if map
            .get(omp_session_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, target))
        {
            map.remove(omp_session_id);
        }
    }

    pub(crate) async fn close_session(&self, omp_session_id: &str, accounts: &AccountPool) {
        self.session_delta_cache.lock().await.remove(omp_session_id);
        let sess_arc = self.sessions.lock().await.remove(omp_session_id);
        let Some(sess_arc) = sess_arc else { return };
        let mut sess = sess_arc.lock().await;
        let acct_id = sess.account_id.clone();
        let backend_opt = accounts.active_backend_for_account(&acct_id).await;
        sess.teardown(
            &self.mcp_server,
            backend_opt.as_deref().map(|b| (acct_id.as_str(), b)),
        )
        .await;
    }

    pub(crate) fn emit_turn_event(&self, event: TurnStreamEvent) {
        let _ = self
            .outbound_tx
            .send(OutboundEvent::TurnEvent { payload: event });
    }

    fn emit_aborted(&self, turn_id: &str) {
        self.emit_turn_event(TurnStreamEvent::Error {
            turn_id: turn_id.to_string(),
            message: "Aborted".to_string(),
            aborted: true,
        });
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

    fn effective_idle_stall_timeout(&self, cfg: &PluginConfig) -> Option<Duration> {
        #[cfg(test)]
        if let Some(ov) = *self.idle_stall_timeout_override.lock().unwrap() {
            return ov;
        }
        if cfg.idle_stall_timeout_secs == 0 {
            None
        } else {
            Some(Duration::from_secs(cfg.idle_stall_timeout_secs))
        }
    }

    pub(crate) async fn run_turn(
        &self,
        accounts: &AccountPool,
        models_cache: &RwLock<Vec<DiscoveredModel>>,
        req: TurnRequest,
        mut cancel_rx: watch::Receiver<bool>,
    ) {
        let turn_id = req.turn_id.clone();
        let session_id = req.session_id.clone();
        let ephemeral = req.ephemeral;

        let res = self
            .run_turn_inner(accounts, models_cache, req, &mut cancel_rx)
            .await;

        self.unregister_turn(&turn_id).await;

        if let Err(err) = &res {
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
        }
        if ephemeral && !matches!(res, Ok(TurnOutcome::PausedForTools)) {
            self.close_session(&session_id, accounts).await;
        }
    }

    async fn resolve_effective_inputs(&self, req: &mut TurnRequest) -> CachedTurnInputs {
        let existing_arc = if req.use_cached_tools || req.use_cached_system_prompt {
            self.sessions.lock().await.get(&req.session_id).cloned()
        } else {
            None
        };
        let cached = if let Some(arc) = &existing_arc {
            let s = arc.lock().await;
            Some(s.cached_inputs.clone())
        } else if req.use_cached_tools || req.use_cached_system_prompt {
            self.session_delta_cache
                .lock()
                .await
                .get(&req.session_id)
                .cloned()
        } else {
            None
        };

        let (tools, tool_fingerprint) = if req.use_cached_tools {
            if let Some(c) = &cached {
                (Arc::clone(&c.tools), c.tool_fingerprint)
            } else {
                let empty = Arc::new(Vec::new());
                let fp = fingerprint_tools(&empty);
                (empty, fp)
            }
        } else {
            let raw = req.tools.take().unwrap_or_default();
            let fp = fingerprint_tools(&raw);
            (Arc::new(raw), fp)
        };

        let (system_prompt, system_prompt_hash) = if req.use_cached_system_prompt {
            if let Some(c) = &cached {
                (c.system_prompt.clone(), c.system_prompt_hash)
            } else {
                (None, hash_str(""))
            }
        } else {
            let sp = extract_system_prompt_text(req.system_prompt.as_ref())
                .map(|text| Arc::<str>::from(sanitize_system_prompt_for_agy(text.trim())));
            let sh = hash_str(sp.as_deref().unwrap_or(""));
            (sp, sh)
        };

        let resolved = CachedTurnInputs {
            tools,
            tool_fingerprint,
            system_prompt,
            system_prompt_hash,
        };

        if !req.ephemeral {
            self.session_delta_cache
                .lock()
                .await
                .insert(req.session_id.clone(), resolved.clone());
        }

        resolved
    }

    async fn run_turn_inner(
        &self,
        accounts: &AccountPool,
        models_cache: &RwLock<Vec<DiscoveredModel>>,
        mut req: TurnRequest,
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

        let effective_inputs = self.resolve_effective_inputs(&mut req).await;

        let mut tried_accounts: HashSet<String> = HashSet::new();
        let mut attempt_errors: Vec<(String, String)> = Vec::new();
        let mut stalled_retried = false;

        loop {
            if *cancel_rx.borrow() {
                self.emit_aborted(&req.turn_id);
                return Ok(TurnOutcome::Aborted);
            }

            let attempted_account = accounts.active_account_id().await;
            let (account_id, backend) = match accounts.ensure_acp_with_account(self).await {
                Ok(pair) => pair,
                Err(err) => {
                    let msg = format!("{err:#}");
                    tried_accounts.insert(attempted_account.clone());
                    attempt_errors.push((attempted_account.clone(), msg.clone()));
                    if let Some(reason) = classify_failover_error(&msg)
                        && accounts
                            .failover_to_next_account(
                                &attempted_account,
                                reason,
                                &msg,
                                &tried_accounts,
                                self,
                            )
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
                    accounts,
                    models_cache,
                    Arc::clone(&backend),
                    &account_id,
                    &req,
                    &cwd,
                    &effective_inputs,
                    cancel_rx,
                )
                .await
            {
                Ok(AttemptOutcome::Turn(outcome)) => {
                    if !matches!(outcome, TurnOutcome::Aborted) {
                        accounts
                            .health_mutex()
                            .lock()
                            .await
                            .record_success(&account_id);
                    }
                    return Ok(outcome);
                }
                Ok(AttemptOutcome::Stalled {
                    emitted_visible_text,
                    idle_secs,
                }) => {
                    // Replace the wedged `agy acp` process cleanly before deciding whether to retry.
                    accounts
                        .reset_acp_backend_if_same(self, &account_id, &backend)
                        .await;

                    if *cancel_rx.borrow() {
                        self.emit_aborted(&req.turn_id);
                        return Ok(TurnOutcome::Aborted);
                    }

                    if !emitted_visible_text && !stalled_retried {
                        stalled_retried = true;
                        self.emit_turn_event(TurnStreamEvent::TurnProgress {
                            turn_id: req.turn_id.clone(),
                            phase: "retrying".to_string(),
                            tool_name: None,
                        });
                        continue;
                    }

                    let message = if stalled_retried {
                        format!(
                            "Antigravity ACP stopped responding after {idle_secs}s of silence (stream stalled upstream after auto-retry)"
                        )
                    } else {
                        format!(
                            "Antigravity ACP stopped responding after {idle_secs}s of silence (stream stalled upstream)"
                        )
                    };
                    self.emit_turn_event(TurnStreamEvent::Error {
                        turn_id: req.turn_id.clone(),
                        message,
                        aborted: false,
                    });
                    return Ok(TurnOutcome::Completed);
                }
                Ok(AttemptOutcome::Failed {
                    message,
                    emitted_any_content,
                }) => {
                    if *cancel_rx.borrow() {
                        self.emit_aborted(&req.turn_id);
                        return Ok(TurnOutcome::Aborted);
                    }

                    if !emitted_any_content {
                        let live_active = accounts.active_account_id().await;
                        if live_active != account_id && !tried_accounts.contains(&live_active) {
                            attempt_errors.push((account_id, message));
                            continue;
                        }
                    }

                    if let Some(reason) = classify_failover_error(&message) {
                        let switched_to = accounts
                            .failover_to_next_account(
                                &account_id,
                                reason,
                                &message,
                                &tried_accounts,
                                self,
                            )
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
                        && accounts
                            .failover_to_next_account(
                                &account_id,
                                reason,
                                &msg,
                                &tried_accounts,
                                self,
                            )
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
        accounts: &AccountPool,
        models_cache: &RwLock<Vec<DiscoveredModel>>,
        backend: Arc<dyn AcpBackend>,
        account_id: &str,
        req: &TurnRequest,
        cwd: &Path,
        effective_inputs: &CachedTurnInputs,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<AttemptOutcome> {
        let cfg = accounts.snapshot_config().await;
        let idle_stall_timeout = self.effective_idle_stall_timeout(&cfg);
        let existing_arc = {
            let map = self.sessions.lock().await;
            map.get(&req.session_id).cloned()
        };

        // Determine if existing session can be reused (must also belong to the same account).
        let reusable_session = if let Some(arc) = existing_arc {
            let existing = tokio::select! {
                biased;
                _ = wait_for_cancel(cancel_rx) => {
                    self.emit_aborted(&req.turn_id);
                    return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
                }
                guard = arc.lock() => guard,
            };
            let reset_reason = if existing.account_id != account_id {
                Some("account_changed")
            } else if existing.cwd != cwd {
                Some("cwd_changed")
            } else if existing.tool_mode != cfg.tool_mode {
                Some("tool_mode_changed")
            } else if existing.cached_inputs.tool_fingerprint != effective_inputs.tool_fingerprint {
                Some("tools_changed")
            } else if existing.cached_inputs.system_prompt_hash
                != effective_inputs.system_prompt_hash
            {
                Some("system_prompt_changed")
            } else if !existing.sync.prefix_matches(&req.messages) {
                Some("prefix_diverged")
            } else {
                None
            };
            if let Some(reason) = reset_reason {
                debug!(
                    omp_session_id = %req.session_id,
                    acp_session_id = %existing.acp_session_id,
                    reason,
                    synced_len = existing.sync.synced_len(),
                    incoming_len = req.messages.len(),
                    "rebuilding ACP session instead of reusing warm session"
                );
                None
            } else {
                drop(existing);
                Some(arc)
            }
        } else {
            None
        };

        let sess_arc = match reusable_session {
            Some(arc) => arc,
            None => {
                if let Some(old_arc) = self.sessions.lock().await.remove(&req.session_id) {
                    let mut old = old_arc.lock().await;
                    old.teardown(&self.mcp_server, Some((account_id, backend.as_ref())))
                        .await;
                }

                let effective_tools = effective_inputs.tools.as_slice();
                let (bridge_opt, mcp_servers, renamed) =
                    if cfg.tool_mode == ToolMode::Bridged && !effective_tools.is_empty() {
                        let bridge = SessionBridge::new(effective_tools);
                        self.mcp_server.register(Arc::clone(&bridge)).await;
                        let url = self.mcp_server.url_for(&bridge.bridge_id);
                        let renamed = bridge.renamed_tools();
                        let server =
                            McpHttpServer::new(OMP_MCP_SERVER_NAME, url, &bridge.bearer_token);
                        (Some(bridge), vec![server], renamed)
                    } else {
                        (None, vec![], vec![])
                    };

                let sys_append = build_system_prompt_append(
                    effective_inputs.system_prompt.as_deref(),
                    cfg.tool_mode,
                    effective_tools,
                    &renamed,
                );

                let created = tokio::select! {
                    biased;
                    _ = wait_for_cancel(cancel_rx) => {
                        unregister_bridge(
                            &self.mcp_server,
                            bridge_opt.as_deref(),
                            "Cancelled by user",
                        )
                        .await;
                        self.emit_aborted(&req.turn_id);
                        return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
                    }
                    res = backend.session_new(cwd, mcp_servers, Some(&sys_append)) => {
                        match res {
                            Ok(c) => c,
                            Err(err) => {
                                unregister_bridge(
                                    &self.mcp_server,
                                    bridge_opt.as_deref(),
                                    "ACP session creation failed",
                                )
                                .await;
                                return Err(err).context("failed to create ACP session");
                            }
                        }
                    }
                };
                accounts.mark_warmed(true);

                // If cancelled or switched to another account while `session/new` was in flight,
                // unregister the bridge bearer token immediately instead of leaking a stale session.
                let backend_still_matches = accounts.backend_matches(account_id, &backend).await;
                if *cancel_rx.borrow() || !backend_still_matches {
                    unregister_bridge(
                        &self.mcp_server,
                        bridge_opt.as_deref(),
                        "ACP session discarded",
                    )
                    .await;
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        backend.session_close(&created.session_id),
                    )
                    .await;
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
                    cached_inputs: effective_inputs.clone(),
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
            }
        };

        if *cancel_rx.borrow() {
            self.emit_aborted(&req.turn_id);
            return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
        }

        let mut sess = tokio::select! {
            biased;
            _ = wait_for_cancel(cancel_rx) => {
                self.emit_aborted(&req.turn_id);
                return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
            }
            guard = sess_arc.lock() => guard,
        };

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
            match await_cancelling_prompt(&mut sess, cancel_rx).await {
                CancelSettleOutcome::Settled => {}
                CancelSettleOutcome::Aborted => {
                    self.emit_aborted(&req.turn_id);
                    return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
                }
                CancelSettleOutcome::TimedOut => {
                    warn!(
                        session_id = %sess.acp_session_id,
                        "previous cancelled ACP prompt wedged past settle timeout; tearing down session and resetting backend"
                    );
                    sess.teardown(&self.mcp_server, None).await;
                    drop(sess);
                    self.remove_session_if_same(&req.session_id, &sess_arc)
                        .await;
                    accounts
                        .reset_acp_backend_if_same(self, account_id, &backend)
                        .await;
                    return Ok(AttemptOutcome::Failed {
                        message: "Previous cancelled ACP prompt did not settle; reset ACP backend"
                            .to_string(),
                        emitted_any_content: false,
                    });
                }
            }

            let desired_effort = {
                let models = models_cache.read().await;
                resolve_effort(
                    &models,
                    &req.model_id,
                    req.reasoning.as_deref(),
                    req.disable_reasoning,
                )
            };

            if sess.current_model.as_deref() != Some(req.model_id.as_str()) {
                let set_res = tokio::select! {
                    biased;
                    _ = wait_for_cancel(cancel_rx) => {
                        self.emit_aborted(&req.turn_id);
                        return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
                    }
                    res = backend.session_set_config_option(
                        &sess.acp_session_id,
                        "model",
                        &req.model_id,
                    ) => res,
                };
                match set_res {
                    Ok(opts) => {
                        let (m, e) = extract_current_model_and_effort(&opts);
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
                let set_res = tokio::select! {
                    biased;
                    _ = wait_for_cancel(cancel_rx) => {
                        self.emit_aborted(&req.turn_id);
                        return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
                    }
                    res = backend.session_set_config_option(
                        &sess.acp_session_id,
                        "thought_level",
                        eff,
                    ) => res,
                };
                match set_res {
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

        // 3. Drive the in-flight prompt until bridged tool batch, completion, failure, stall, or cancellation.
        let coalesce = Duration::from_millis(cfg.batch_coalesce_ms.clamp(5, 500));
        let mut cancel_retry_idx = 0usize;
        let mut outcome = loop {
            let attempt = self
                .drive_in_flight(
                    backend.as_ref(),
                    &mut sess,
                    &req.turn_id,
                    coalesce,
                    idle_stall_timeout,
                    cancel_rx,
                )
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

        // Hard cancel escalation: if cancellation retries exhausted while still stuck in cancelling,
        // tear down the wedged session and reset the backend so the next turn recovers cleanly.
        let wedged_cancel = matches!(
            &outcome,
            AttemptOutcome::Failed { message, .. } if is_prompt_cancelling_error(message)
        );
        if wedged_cancel {
            warn!(
                session_id = %sess.acp_session_id,
                "ACP prompt remained in cancelling state after all retries; tearing down session and resetting backend"
            );
            sess.teardown(&self.mcp_server, None).await;
            drop(sess);
            self.remove_session_if_same(&req.session_id, &sess_arc)
                .await;
            accounts
                .reset_acp_backend_if_same(self, account_id, &backend)
                .await;
            return Ok(outcome);
        }

        // Only commit `req.messages` once the turn succeeds or pauses for tools, so failed, stalled,
        // or aborted turns never leave unsent messages marked as synced.
        match &mut outcome {
            AttemptOutcome::Turn(TurnOutcome::Completed | TurnOutcome::PausedForTools) => {
                sess.sync.commit(&req.messages);
            }
            AttemptOutcome::Stalled { .. } => {
                sess.teardown(&self.mcp_server, None).await;
                drop(sess);
                self.remove_session_if_same(&req.session_id, &sess_arc)
                    .await;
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
        idle_stall_timeout: Option<Duration>,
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
        let mut emission = UpdateEmission::default();
        let mut last_activity = tokio::time::Instant::now();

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
                            last_activity = tokio::time::Instant::now();
                            emission.merge(self.handle_session_update(&mut inflight, turn_id, ev));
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
                    last_activity = tokio::time::Instant::now();
                    if let Some(bridge) = &bridge_opt {
                        // Brief adaptive coalesce window so parallel sibling MCP calls land in the
                        // same batch AND any in-flight `usage_update` notification is captured.
                        emission.merge(
                            self.drain_updates_during_window(&mut inflight, turn_id, coalesce, bridge)
                                .await,
                        );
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
                        emission.merge(self.handle_session_update(&mut inflight, turn_id, ev));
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
                                emitted_any_content: emission.any_content,
                            };
                        }
                        Err(_) => {
                            let msg = "ACP prompt worker terminated unexpectedly".to_string();
                            if let Some(bridge) = &bridge_opt {
                                bridge.fail_all_pending(&msg);
                            }
                            return AttemptOutcome::Failed {
                                message: msg,
                                emitted_any_content: emission.any_content,
                            };
                        }
                    }
                }

                _ = async {
                    match idle_stall_timeout {
                        Some(limit) => tokio::time::sleep_until(last_activity + limit).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let idle_secs = idle_stall_timeout
                        .map(|d| d.as_secs().max(1))
                        .unwrap_or(0);
                    warn!(
                        session_id = %sess.acp_session_id,
                        turn_id = %turn_id,
                        idle_secs,
                        emitted_visible_text = emission.visible_text,
                        "ACP prompt stream stalled with no upstream activity"
                    );
                    let _ = backend.session_cancel(&sess.acp_session_id);
                    if let Some(bridge) = &bridge_opt {
                        bridge.fail_all_pending("ACP stream stalled");
                    }
                    return AttemptOutcome::Stalled {
                        emitted_visible_text: emission.visible_text,
                        idle_secs,
                    };
                }
            }
        }
    }

    async fn drain_updates_during_window(
        &self,
        inflight: &mut InFlightPrompt,
        turn_id: &str,
        window: Duration,
        bridge: &SessionBridge,
    ) -> UpdateEmission {
        let mut emission = UpdateEmission::default();
        let now = tokio::time::Instant::now();
        let hard_deadline = now + window;
        let idle_tail = window.min(Duration::from_millis(ADAPTIVE_COALESCE_TAIL_MS));
        let mut tail_deadline = (now + idle_tail).min(hard_deadline);
        let mut seen_pending = bridge.pending_count();

        loop {
            let now = tokio::time::Instant::now();
            let rem = tail_deadline.saturating_duration_since(now);
            if !rem.is_zero() {
                match tokio::time::timeout(rem, inflight.stream.updates_rx.recv()).await {
                    Ok(Some(ev)) => {
                        emission.merge(self.handle_session_update(inflight, turn_id, ev));
                        let next_now = tokio::time::Instant::now();
                        seen_pending = bridge.pending_count();
                        tail_deadline = (next_now + idle_tail).min(hard_deadline);
                        continue;
                    }
                    Ok(None) => break,
                    Err(_) => {}
                }
            }
            let current_pending = bridge.pending_count();
            let next_now = tokio::time::Instant::now();
            if current_pending > seen_pending && next_now < hard_deadline {
                seen_pending = current_pending;
                tail_deadline = (next_now + idle_tail).min(hard_deadline);
                continue;
            }
            break;
        }
        emission
    }

    fn handle_session_update(
        &self,
        inflight: &mut InFlightPrompt,
        turn_id: &str,
        ev: SessionUpdateEvent,
    ) -> UpdateEmission {
        match ev {
            SessionUpdateEvent::AgentThoughtChunk { text, .. } if !text.is_empty() => {
                self.emit_turn_event(TurnStreamEvent::ThinkingDelta {
                    turn_id: turn_id.to_string(),
                    delta: text,
                });
                UpdateEmission {
                    any_content: true,
                    visible_text: false,
                }
            }
            SessionUpdateEvent::AgentMessageChunk { text, .. } if !text.is_empty() => {
                self.emit_turn_event(TurnStreamEvent::TextDelta {
                    turn_id: turn_id.to_string(),
                    delta: text,
                });
                UpdateEmission {
                    any_content: true,
                    visible_text: true,
                }
            }
            SessionUpdateEvent::ToolCall { info, .. }
            | SessionUpdateEvent::ToolCallUpdate { info, .. } => {
                let tool_name = extract_progress_tool_name(&info);
                self.emit_turn_event(TurnStreamEvent::TurnProgress {
                    turn_id: turn_id.to_string(),
                    phase: "tool_call".to_string(),
                    tool_name,
                });
                UpdateEmission::default()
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
                UpdateEmission::default()
            }
            _ => UpdateEmission::default(),
        }
    }
}

/// Extract a clean tool name for `TurnProgress { phase: "tool_call" }` by stripping bridged
/// `mcp__omp__`, `omp__`, or suffixed `omp_<hex>__` / `omp-<id>__` prefixes.
pub(crate) fn extract_progress_tool_name(info: &AcpToolCallInfo) -> Option<String> {
    let raw = if !info.name.trim().is_empty() {
        info.name.trim()
    } else {
        info.title.as_deref().map(str::trim).unwrap_or("")
    };
    if raw.is_empty() {
        return None;
    }

    let candidate = raw.strip_prefix("mcp__").unwrap_or(raw);
    let stripped = match candidate.split_once("__") {
        Some((server, tool)) if is_bridged_omp_server_name(server) => tool,
        _ => raw,
    };

    let clean = stripped.trim();
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_string())
    }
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

async fn unregister_bridge(
    mcp_server: &LoopbackMcpServer,
    bridge: Option<&SessionBridge>,
    reason: &str,
) {
    if let Some(bridge) = bridge {
        mcp_server.unregister(&bridge.bridge_id).await;
        bridge.fail_all_pending(reason);
    }
}

pub(crate) async fn wait_for_cancel(rx: &mut watch::Receiver<bool>) {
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

fn park_cancelling_prompt(sess: &mut ManagedSession, mut stream: PromptStream) {
    stream.updates_rx.close();
    while stream.updates_rx.try_recv().is_ok() {}
    sess.cancelling_prompt = Some(stream);
}

/// Wait for any previously cancelled `session/prompt` RPC on this ACP session to settle before
/// issuing the next `session/prompt`.
async fn await_cancelling_prompt(
    sess: &mut ManagedSession,
    cancel_rx: &mut watch::Receiver<bool>,
) -> CancelSettleOutcome {
    let Some(mut prev) = sess.cancelling_prompt.take() else {
        return CancelSettleOutcome::Settled;
    };
    if *cancel_rx.borrow() {
        sess.cancelling_prompt = Some(prev);
        return CancelSettleOutcome::Aborted;
    }
    debug!(
        session_id = %sess.acp_session_id,
        "waiting for previously cancelled ACP prompt to finish before starting next turn"
    );
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel_rx) => {
            sess.cancelling_prompt = Some(prev);
            CancelSettleOutcome::Aborted
        }
        res = tokio::time::timeout(CANCEL_SETTLE_TIMEOUT, &mut prev.done_rx) => {
            match res {
                Ok(_) => {
                    debug!(
                        session_id = %sess.acp_session_id,
                        "previous cancelled ACP prompt finished cleanly"
                    );
                    CancelSettleOutcome::Settled
                }
                Err(_) => {
                    warn!(
                        session_id = %sess.acp_session_id,
                        "timed out waiting for cancelled ACP prompt to finish"
                    );
                    CancelSettleOutcome::TimedOut
                }
            }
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
