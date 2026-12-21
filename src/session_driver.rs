use crate::account_pool::{AccountPool, ConnectedBackend, SessionLifecycle};
use crate::accounts::{classify_failover_error, is_acp_transport_loss_error};
use crate::acp::client::{AcpBackend, PromptStream, wait_for_cancel};
use crate::acp::protocol::McpHttpServer;
use crate::config::{PluginConfig, ToolMode};
use crate::mcp::bridge::{OmpToolDef, SessionBridge, fingerprint_tools};
use crate::mcp::server::LoopbackMcpServer;
use crate::models::DiscoveredModel;
use crate::permissions::OMP_MCP_SERVER_NAME;
use crate::prompt_format::{
    build_system_prompt_append, extract_system_prompt_text, sanitize_system_prompt_for_agy,
};
use crate::sync::{ConversationSync, UsageTracker, hash_str};
use crate::turn_loop::{
    AttemptOutcome, CancelSettleOutcome, ConfigSyncOutcome, InFlightPrompt, TurnOutcome,
    drive_with_cancel_retries, emit_aborted, emit_turn_event, enrich_prompt_failure_message,
    extract_current_model_and_effort, format_turn_errors, is_missing_model_executor_error,
    is_prompt_cancelling_error, settle_cancelled_prompt, sync_session_config, try_resume_in_flight,
};
use crate::types::{OutboundEvent, TurnRequest, TurnStreamEvent};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock, mpsc, watch};
use tracing::{debug, warn};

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
    pub(crate) backend_gen: u64,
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
        backend: Option<(&str, u64, &dyn AcpBackend)>,
    ) {
        unregister_bridge(mcp_server, self.bridge.as_deref(), "ACP session closed").await;
        self.in_flight.take();
        self.cancelling_prompt.take();
        if let Some((acct_id, backend_gen, b)) = backend
            && acct_id == self.account_id
            && backend_gen == self.backend_gen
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

#[derive(Clone)]
struct SessionEntry {
    backend_gen: u64,
    bridge: Option<Arc<SessionBridge>>,
    session: Arc<Mutex<ManagedSession>>,
}

enum SessionReadyOutcome {
    Ready(Arc<Mutex<ManagedSession>>),
    EarlyReturn(AttemptOutcome),
}

pub(crate) type SessionDeltaCache = HashMap<String, CachedTurnInputs>;

pub(crate) struct SessionDriver {
    sessions: Mutex<HashMap<String, SessionEntry>>,
    session_delta_cache: Mutex<SessionDeltaCache>,
    active_turns: Mutex<HashMap<String, watch::Sender<bool>>>,
    mcp_server: Arc<LoopbackMcpServer>,
    outbound_tx: mpsc::UnboundedSender<OutboundEvent>,
    #[cfg(test)]
    idle_stall_timeout_override: std::sync::Mutex<Option<Option<Duration>>>,
}

impl SessionLifecycle for SessionDriver {
    async fn cancel_all_turns(&self) {
        let map = self.active_turns.lock().await;
        for tx in map.values() {
            let _ = tx.send(true);
        }
    }

    async fn teardown_sessions_up_to_generation(&self, max_generation: u64) {
        let removed: Vec<SessionEntry> = {
            let mut map = self.sessions.lock().await;
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, entry)| entry.backend_gen <= max_generation)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        self.cleanup_detached_entries(removed).await;
    }

    async fn teardown_sessions_for_generation(&self, generation: u64) {
        let removed: Vec<SessionEntry> = {
            let mut map = self.sessions.lock().await;
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, entry)| entry.backend_gen == generation)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        self.cleanup_detached_entries(removed).await;
    }

    fn set_tool_timeout_secs(&self, secs: u64) {
        self.mcp_server.set_tool_timeout_secs(secs);
    }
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

    pub(crate) async fn active_session_count(&self) -> usize {
        self.sessions.lock().await.len()
    }

    async fn active_turn_count(&self) -> usize {
        self.active_turns.lock().await.len()
    }

    async fn cleanup_detached_entries(&self, removed: Vec<SessionEntry>) {
        for entry in removed {
            // Unregister the loopback MCP bridge immediately without waiting for `entry.session`
            // so failover/reset never stalls behind a sibling turn's `ManagedSession` mutex.
            unregister_bridge(&self.mcp_server, entry.bridge.as_deref(), "ACP session closed")
                .await;
            if let Ok(mut sess) = entry.session.try_lock() {
                sess.in_flight.take();
                sess.cancelling_prompt.take();
            }
        }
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

    async fn remove_session_if_same(
        &self,
        omp_session_id: &str,
        target: &Arc<Mutex<ManagedSession>>,
    ) {
        let mut map = self.sessions.lock().await;
        if map
            .get(omp_session_id)
            .is_some_and(|cur| Arc::ptr_eq(&cur.session, target))
        {
            map.remove(omp_session_id);
        }
    }

    pub(crate) async fn close_session(&self, omp_session_id: &str, accounts: &AccountPool) {
        self.session_delta_cache.lock().await.remove(omp_session_id);
        let entry = self.sessions.lock().await.remove(omp_session_id);
        let Some(entry) = entry else { return };
        let mut sess = entry.session.lock().await;
        let acct_id = sess.account_id.clone();
        let backend_opt = accounts.active_backend_for_account(&acct_id).await;
        sess.teardown(
            &self.mcp_server,
            backend_opt
                .as_ref()
                .map(|(backend_gen, b)| (acct_id.as_str(), *backend_gen, b.as_ref())),
        )
        .await;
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
            emit_turn_event(
                &self.outbound_tx,
                TurnStreamEvent::Error {
                    turn_id,
                    message: if aborted {
                        "Aborted".to_string()
                    } else {
                        format!("{err:#}")
                    },
                    aborted,
                },
            );
        }
        if ephemeral && !matches!(res, Ok(TurnOutcome::PausedForTools)) {
            self.close_session(&session_id, accounts).await;
        }
    }

    async fn resolve_effective_inputs(&self, req: &mut TurnRequest) -> CachedTurnInputs {
        let existing_arc = if req.use_cached_tools || req.use_cached_system_prompt {
            self.sessions
                .lock()
                .await
                .get(&req.session_id)
                .map(|e| Arc::clone(&e.session))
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

        let mut cache_miss = false;
        let (tools, tool_fingerprint) = if req.use_cached_tools {
            if let Some(c) = &cached {
                (Arc::clone(&c.tools), c.tool_fingerprint)
            } else {
                cache_miss = true;
                warn!(
                    session_id = %req.session_id,
                    turn_id = %req.turn_id,
                    "use_cached_tools requested on cache miss; using empty fallback without persisting"
                );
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
                cache_miss = true;
                warn!(
                    session_id = %req.session_id,
                    turn_id = %req.turn_id,
                    "use_cached_system_prompt requested on cache miss; using empty fallback without persisting"
                );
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

        let pure_cache_hit =
            req.use_cached_tools && req.use_cached_system_prompt && cached.is_some();
        if !req.ephemeral && !cache_miss && !pure_cache_hit {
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
            emit_aborted(&self.outbound_tx, &req.turn_id);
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
        let mut backend_replaced_retries: u8 = 0;
        let mut transport_loss_retries: u8 = 0;

        loop {
            if *cancel_rx.borrow() {
                emit_aborted(&self.outbound_tx, &req.turn_id);
                return Ok(TurnOutcome::Aborted);
            }

            let attempted_account = accounts.active_account_id().await;
            let ConnectedBackend {
                account_id,
                generation: backend_gen,
                backend,
            } = match accounts.ensure_acp_with_account(self).await {
                Ok(conn) => conn,
                Err(err) => {
                    let msg = format!("{err:#}");
                    if let Some(reason) = classify_failover_error(&msg) {
                        tried_accounts.insert(attempted_account.clone());
                        attempt_errors.push((attempted_account.clone(), msg.clone()));
                        if accounts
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
                            emit_retrying(&self.outbound_tx, &req.turn_id);
                            continue;
                        }
                        return Err(format_turn_errors(&attempt_errors));
                    }
                    if transport_loss_retries < 1 && is_acp_transport_loss_error(&msg) {
                        transport_loss_retries += 1;
                        warn!(
                            turn_id = %req.turn_id,
                            account = %attempted_account,
                            "ACP connect failed with transient process exit; retrying once: {msg}"
                        );
                        emit_retrying(&self.outbound_tx, &req.turn_id);
                        continue;
                    }
                    attempt_errors.push((attempted_account, msg));
                    return Err(format_turn_errors(&attempt_errors));
                }
            };

            if *cancel_rx.borrow() {
                emit_aborted(&self.outbound_tx, &req.turn_id);
                return Ok(TurnOutcome::Aborted);
            }

            tried_accounts.insert(account_id.clone());

            let (message, emitted_visible_text) = match self
                .run_turn_attempt(
                    accounts,
                    models_cache,
                    Arc::clone(&backend),
                    &account_id,
                    backend_gen,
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
                    // Only reset the shared `agy acp` process when no healthy sibling turns are
                    // active, when the retry also stalled, or when the process already died.
                    // Otherwise only this stalled session is torn down so concurrent turns stay up.
                    let should_reset_backend = self.active_turn_count().await <= 1
                        || stalled_retried
                        || !backend.is_alive().await;
                    if should_reset_backend {
                        accounts
                            .reset_acp_backend_if_same(self, &account_id, backend_gen, &backend)
                            .await;
                    }

                    if *cancel_rx.borrow() {
                        emit_aborted(&self.outbound_tx, &req.turn_id);
                        return Ok(TurnOutcome::Aborted);
                    }

                    if !emitted_visible_text && !stalled_retried {
                        stalled_retried = true;
                        emit_retrying(&self.outbound_tx, &req.turn_id);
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
                    emit_turn_event(
                        &self.outbound_tx,
                        TurnStreamEvent::Error {
                            turn_id: req.turn_id.clone(),
                            message,
                            aborted: false,
                        },
                    );
                    return Ok(TurnOutcome::Completed);
                }
                Ok(AttemptOutcome::BackendReplaced) => {
                    if *cancel_rx.borrow() {
                        emit_aborted(&self.outbound_tx, &req.turn_id);
                        return Ok(TurnOutcome::Aborted);
                    }
                    let live_active = accounts.active_account_id().await;
                    let can_retry_same = live_active == account_id && backend_replaced_retries < 2;
                    let can_retry_other =
                        live_active != account_id && !tried_accounts.contains(&live_active);
                    if can_retry_same || can_retry_other {
                        if can_retry_same {
                            backend_replaced_retries += 1;
                        }
                        emit_retrying(&self.outbound_tx, &req.turn_id);
                        continue;
                    }
                    emit_turn_event(
                        &self.outbound_tx,
                        TurnStreamEvent::Error {
                            turn_id: req.turn_id.clone(),
                            message: "ACP backend was replaced repeatedly while creating session"
                                .to_string(),
                            aborted: false,
                        },
                    );
                    return Ok(TurnOutcome::Completed);
                }
                Ok(AttemptOutcome::Failed {
                    message,
                    emitted_visible_text,
                }) => (message, emitted_visible_text),
                Err(err) => (format!("{err:#}"), false),
            };

            if *cancel_rx.borrow() {
                emit_aborted(&self.outbound_tx, &req.turn_id);
                return Ok(TurnOutcome::Aborted);
            }

            let backend_replaced = !accounts
                .backend_matches(&account_id, backend_gen, &backend)
                .await;
            let transport_lost =
                is_acp_transport_loss_error(&message) || !backend.is_alive().await;

            // 1. If a concurrent turn already switched the active account before visible output,
            //    immediately adopt the new account without double-failing over or polluting errors.
            if !emitted_visible_text {
                let live_active = accounts.active_account_id().await;
                if live_active != account_id && !tried_accounts.contains(&live_active) {
                    if !backend_replaced && !transport_lost {
                        attempt_errors.push((account_id, message));
                    }
                    emit_retrying(&self.outbound_tx, &req.turn_id);
                    continue;
                }
            }

            // 2. Check quota / auth / overload failover BEFORE same-account transport retries so
            //    an exit triggered by 429/401/503 in stderr fails over instead of retrying the same account.
            let failover_reason = classify_failover_error(&message);
            if let Some(reason) = failover_reason {
                let switched_to = accounts
                    .failover_to_next_account(
                        &account_id,
                        reason,
                        &message,
                        &tried_accounts,
                        self,
                    )
                    .await;
                if !emitted_visible_text && switched_to.is_some() {
                    attempt_errors.push((account_id, message));
                    emit_retrying(&self.outbound_tx, &req.turn_id);
                    continue;
                }
                if emitted_visible_text {
                    if transport_lost {
                        accounts
                            .reset_acp_backend_if_same(self, &account_id, backend_gen, &backend)
                            .await;
                    }
                    let suffix = match switched_to {
                        Some(next) => format!(
                            " (auto-failover armed next account '{next}' for subsequent turns)"
                        ),
                        None => String::new(),
                    };
                    emit_turn_event(
                        &self.outbound_tx,
                        TurnStreamEvent::Error {
                            turn_id: req.turn_id.clone(),
                            message: format!("{message}{suffix}"),
                            aborted: false,
                        },
                    );
                    return Ok(TurnOutcome::Completed);
                }
            }

            // 3. Recover transparently when `agy acp` crashed/exited unexpectedly (`-32099`) or
            //    was replaced/shut down underneath this turn (`-32000`) before any visible text.
            if backend_replaced || transport_lost {
                accounts
                    .reset_acp_backend_if_same(self, &account_id, backend_gen, &backend)
                    .await;

                if !emitted_visible_text {
                    let live_active = accounts.active_account_id().await;
                    let can_retry_other =
                        live_active != account_id && !tried_accounts.contains(&live_active);
                    let can_retry_same = live_active == account_id
                        && failover_reason.is_none()
                        && transport_loss_retries < 2;
                    if can_retry_other || can_retry_same {
                        if can_retry_same {
                            transport_loss_retries += 1;
                        }
                        warn!(
                            turn_id = %req.turn_id,
                            account = %account_id,
                            backend_replaced,
                            retry = transport_loss_retries,
                            "ACP process lost before visible output; reconnecting and retrying turn: {message}"
                        );
                        emit_retrying(&self.outbound_tx, &req.turn_id);
                        continue;
                    }
                }
            }

            attempt_errors.push((account_id, message));
            let final_err = format_turn_errors(&attempt_errors);
            emit_turn_event(
                &self.outbound_tx,
                TurnStreamEvent::Error {
                    turn_id: req.turn_id.clone(),
                    message: format!("{final_err:#}"),
                    aborted: false,
                },
            );
            return Ok(TurnOutcome::Completed);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_turn_attempt(
        &self,
        accounts: &AccountPool,
        models_cache: &RwLock<Vec<DiscoveredModel>>,
        backend: Arc<dyn AcpBackend>,
        account_id: &str,
        backend_gen: u64,
        req: &TurnRequest,
        cwd: &Path,
        effective_inputs: &CachedTurnInputs,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<AttemptOutcome> {
        let cfg = accounts.snapshot_config().await;
        let idle_stall_timeout = self.effective_idle_stall_timeout(&cfg);

        let sess_arc = match self
            .ensure_session_ready(
                accounts,
                &backend,
                account_id,
                backend_gen,
                req,
                cwd,
                &cfg,
                effective_inputs,
                cancel_rx,
            )
            .await?
        {
            SessionReadyOutcome::Ready(arc) => arc,
            SessionReadyOutcome::EarlyReturn(outcome) => return Ok(outcome),
        };

        if *cancel_rx.borrow() {
            emit_aborted(&self.outbound_tx, &req.turn_id);
            return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
        }

        let mut sess = tokio::select! {
            biased;
            _ = wait_for_cancel(cancel_rx) => {
                emit_aborted(&self.outbound_tx, &req.turn_id);
                return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
            }
            guard = sess_arc.lock() => guard,
        };

        let resumed_in_flight = {
            let s = &mut *sess;
            try_resume_in_flight(
                &s.acp_session_id,
                s.bridge.as_ref(),
                &s.sync,
                &mut s.in_flight,
                &mut s.cancelling_prompt,
                backend.as_ref(),
                &req.messages,
            )
        };

        let mut model_set_err: Option<String> = None;
        if !resumed_in_flight {
            let sess_ref = &mut *sess;
            match settle_cancelled_prompt(
                &mut sess_ref.cancelling_prompt,
                &sess_ref.acp_session_id,
                cancel_rx,
            )
            .await
            {
                CancelSettleOutcome::Settled => {}
                CancelSettleOutcome::Aborted => {
                    emit_aborted(&self.outbound_tx, &req.turn_id);
                    return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
                }
                CancelSettleOutcome::TimedOut => {
                    warn!(
                        session_id = %sess.acp_session_id,
                        "previous cancelled ACP prompt wedged past settle timeout; tearing down session and recovering"
                    );
                    sess.teardown(&self.mcp_server, None).await;
                    drop(sess);
                    self.remove_session_if_same(&req.session_id, &sess_arc)
                        .await;
                    if self.active_turn_count().await <= 1 || !backend.is_alive().await {
                        accounts
                            .reset_acp_backend_if_same(self, account_id, backend_gen, &backend)
                            .await;
                    }
                    return Ok(AttemptOutcome::BackendReplaced);
                }
            }

            let sess_ref = &mut *sess;
            match sync_session_config(
                &sess_ref.acp_session_id,
                &mut sess_ref.current_model,
                &mut sess_ref.current_effort,
                backend.as_ref(),
                models_cache,
                req,
                cancel_rx,
            )
            .await
            {
                ConfigSyncOutcome::Synced { model_set_err: err } => model_set_err = err,
                ConfigSyncOutcome::TransportLost(err_msg) => {
                    sess.teardown(&self.mcp_server, None).await;
                    drop(sess);
                    self.remove_session_if_same(&req.session_id, &sess_arc)
                        .await;
                    return Ok(AttemptOutcome::Failed {
                        message: err_msg,
                        emitted_visible_text: false,
                    });
                }
                ConfigSyncOutcome::Aborted => {
                    emit_aborted(&self.outbound_tx, &req.turn_id);
                    return Ok(AttemptOutcome::Turn(TurnOutcome::Aborted));
                }
            }

            if *cancel_rx.borrow() {
                emit_aborted(&self.outbound_tx, &req.turn_id);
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

        let coalesce = Duration::from_millis(cfg.batch_coalesce_ms.clamp(5, 500));
        let mut outcome = {
            let s = &mut *sess;
            drive_with_cancel_retries(
                &self.outbound_tx,
                backend.as_ref(),
                &s.acp_session_id,
                s.bridge.as_ref(),
                &s.sync,
                &mut s.in_flight,
                &mut s.cancelling_prompt,
                req,
                resumed_in_flight,
                coalesce,
                idle_stall_timeout,
                cancel_rx,
            )
            .await
        };

        let wedged_cancel = matches!(
            &outcome,
            AttemptOutcome::Failed { message, .. } if is_prompt_cancelling_error(message)
        );
        if wedged_cancel {
            warn!(
                session_id = %sess.acp_session_id,
                "ACP prompt remained in cancelling state after all retries; tearing down session"
            );
            sess.teardown(&self.mcp_server, None).await;
            drop(sess);
            self.remove_session_if_same(&req.session_id, &sess_arc)
                .await;
            if self.active_turn_count().await <= 1 || !backend.is_alive().await {
                accounts
                    .reset_acp_backend_if_same(self, account_id, backend_gen, &backend)
                    .await;
            }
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
            AttemptOutcome::Turn(TurnOutcome::Aborted) | AttemptOutcome::BackendReplaced => {}
        }

        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    async fn ensure_session_ready(
        &self,
        accounts: &AccountPool,
        backend: &Arc<dyn AcpBackend>,
        account_id: &str,
        backend_gen: u64,
        req: &TurnRequest,
        cwd: &Path,
        cfg: &PluginConfig,
        effective_inputs: &CachedTurnInputs,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<SessionReadyOutcome> {
        let existing_arc = self
            .sessions
            .lock()
            .await
            .get(&req.session_id)
            .map(|e| Arc::clone(&e.session));

        if let Some(arc) = existing_arc {
            let existing = tokio::select! {
                biased;
                _ = wait_for_cancel(cancel_rx) => {
                    emit_aborted(&self.outbound_tx, &req.turn_id);
                    return Ok(SessionReadyOutcome::EarlyReturn(AttemptOutcome::Turn(
                        TurnOutcome::Aborted,
                    )));
                }
                guard = arc.lock() => guard,
            };
            let reset_reason = if existing.account_id != account_id {
                Some("account_changed")
            } else if existing.backend_gen != backend_gen {
                Some("backend_restarted")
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
            } else {
                drop(existing);
                return Ok(SessionReadyOutcome::Ready(arc));
            }
        }

        if let Some(old_entry) = self.sessions.lock().await.remove(&req.session_id) {
            let mut old = old_entry.session.lock().await;
            old.teardown(
                &self.mcp_server,
                Some((account_id, backend_gen, backend.as_ref())),
            )
            .await;
        }

        let effective_tools = effective_inputs.tools.as_slice();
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
                emit_aborted(&self.outbound_tx, &req.turn_id);
                return Ok(SessionReadyOutcome::EarlyReturn(AttemptOutcome::Turn(
                    TurnOutcome::Aborted,
                )));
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
        let backend_still_matches = accounts
            .backend_matches(account_id, backend_gen, backend)
            .await;
        if *cancel_rx.borrow() || !backend_still_matches {
            unregister_bridge(
                &self.mcp_server,
                bridge_opt.as_deref(),
                "ACP session discarded",
            )
            .await;
            if backend_still_matches && backend.is_alive().await {
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    backend.session_close(&created.session_id),
                )
                .await;
            }
            if *cancel_rx.borrow() {
                emit_aborted(&self.outbound_tx, &req.turn_id);
                return Ok(SessionReadyOutcome::EarlyReturn(AttemptOutcome::Turn(
                    TurnOutcome::Aborted,
                )));
            }
            return Ok(SessionReadyOutcome::EarlyReturn(
                AttemptOutcome::BackendReplaced,
            ));
        }

        let (initial_model, initial_effort) =
            extract_current_model_and_effort(&created.config_options);

        let managed = Arc::new(Mutex::new(ManagedSession {
            account_id: account_id.to_string(),
            backend_gen,
            acp_session_id: created.session_id,
            cwd: cwd.to_path_buf(),
            bridge: bridge_opt.clone(),
            cached_inputs: effective_inputs.clone(),
            tool_mode: cfg.tool_mode,
            current_model: initial_model,
            current_effort: initial_effort,
            sync: ConversationSync::new(),
            in_flight: None,
            cancelling_prompt: None,
        }));

        self.sessions.lock().await.insert(
            req.session_id.clone(),
            SessionEntry {
                backend_gen,
                bridge: bridge_opt,
                session: Arc::clone(&managed),
            },
        );
        Ok(SessionReadyOutcome::Ready(managed))
    }
}

fn emit_retrying(outbound_tx: &mpsc::UnboundedSender<OutboundEvent>, turn_id: &str) {
    emit_turn_event(
        outbound_tx,
        TurnStreamEvent::TurnProgress {
            turn_id: turn_id.to_string(),
            phase: "retrying".to_string(),
            tool_name: None,
        },
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_req(
        session_id: &str,
        use_cached_tools: bool,
        use_cached_system_prompt: bool,
    ) -> TurnRequest {
        TurnRequest {
            turn_id: "t1".into(),
            session_id: session_id.into(),
            model_id: "gemini-3-pro".into(),
            reasoning: None,
            disable_reasoning: false,
            cwd: None,
            system_prompt: None,
            use_cached_system_prompt,
            tools: None,
            use_cached_tools,
            tool_choice: None,
            ephemeral: false,
            messages: vec![],
        }
    }

    #[tokio::test]
    async fn cache_miss_does_not_poison_session_delta_cache() {
        let mcp = Arc::new(LoopbackMcpServer::start(30).await.unwrap());
        let (tx, _rx) = mpsc::unbounded_channel();
        let driver = SessionDriver::new(mcp, tx);

        // 1. Turn with use_cached_tools + use_cached_system_prompt on an unknown session (miss).
        let mut miss_req = make_req("sess_1", true, true);
        let fallback = driver.resolve_effective_inputs(&mut miss_req).await;
        assert!(fallback.tools.is_empty());
        assert!(fallback.system_prompt.is_none());
        assert!(
            !driver.session_delta_cache.lock().await.contains_key("sess_1"),
            "cache miss fallback must NOT be persisted into session_delta_cache"
        );

        // 2. Subsequent turn supplies real tools + system prompt -> gets cached.
        let mut populate_req = make_req("sess_1", false, false);
        populate_req.tools = Some(vec![OmpToolDef {
            name: "read".into(),
            description: "Read file".into(),
            parameters: json!({"type": "object"}),
        }]);
        populate_req.system_prompt = Some(json!("Be helpful"));
        let populated = driver.resolve_effective_inputs(&mut populate_req).await;
        assert_eq!(populated.tools.len(), 1);
        assert_eq!(populated.system_prompt.as_deref(), Some("Be helpful"));

        // 3. Pure cache hit reuses cached values cleanly.
        let mut hit_req = make_req("sess_1", true, true);
        let hit = driver.resolve_effective_inputs(&mut hit_req).await;
        assert_eq!(hit.tools.len(), 1);
        assert_eq!(hit.tools[0].name, "read");
        assert_eq!(hit.system_prompt.as_deref(), Some("Be helpful"));
    }

    #[tokio::test]
    async fn partial_cache_miss_does_not_poison_delta_cache() {
        let mcp = Arc::new(LoopbackMcpServer::start(30).await.unwrap());
        let (tx, _rx) = mpsc::unbounded_channel();
        let driver = SessionDriver::new(mcp, tx);

        let mut partial_miss = make_req("sess_2", true, false);
        partial_miss.system_prompt = Some(json!("Fresh prompt"));
        let resolved = driver.resolve_effective_inputs(&mut partial_miss).await;
        assert!(resolved.tools.is_empty());
        assert_eq!(resolved.system_prompt.as_deref(), Some("Fresh prompt"));
        assert!(
            !driver.session_delta_cache.lock().await.contains_key("sess_2"),
            "partial cache miss must NOT persist empty tools into session_delta_cache"
        );
    }
}
