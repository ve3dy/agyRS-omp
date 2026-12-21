use crate::accounts::{
    AccountAuthProbe, AccountHealthTracker, FailoverReason, sweep_stale_pending_account_dirs,
};
use crate::acp::client::{AcpBackend, BoxFuture, PermissionHandler};
use crate::acp::protocol::PermissionOutcome;
use crate::config::{
    PermissionMode, PluginConfig, ToolMode, clamp_idle_stall_timeout_secs, config_path,
};
use crate::fs_util::ConfigFileLock;
use crate::permissions::{PermissionDecision, PermissionPolicy};
use crate::types::{ConfigPatch, OutboundEvent};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};
use tracing::{info, warn};
use uuid::Uuid;

/// Decoupled lifecycle interface implemented by `SessionDriver` so `AccountPool` has zero
/// dependency on `session_driver` (eliminating the `AccountPool <-> SessionDriver` cycle).
pub(crate) trait SessionLifecycle: Sync {
    fn cancel_all_turns(&self) -> impl Future<Output = ()> + Send;
    /// Remove and clean up all sessions whose backend generation is `<= max_generation`
    /// without touching sessions created on newer generations or blocking on turn locks.
    fn teardown_sessions_up_to_generation(
        &self,
        max_generation: u64,
    ) -> impl Future<Output = ()> + Send;
    /// Remove and clean up all sessions belonging to a single exact backend generation.
    fn teardown_sessions_for_generation(&self, generation: u64) -> impl Future<Output = ()> + Send;
    fn set_tool_timeout_secs(&self, secs: u64);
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

pub(crate) struct ActiveBackend {
    pub(crate) account_id: String,
    pub(crate) generation: u64,
    pub(crate) backend: Arc<dyn AcpBackend>,
}

pub(crate) struct ConnectedBackend {
    pub(crate) account_id: String,
    pub(crate) generation: u64,
    pub(crate) backend: Arc<dyn AcpBackend>,
}

pub(crate) type BackendConnector = Arc<
    dyn Fn(PluginConfig, PermissionHandler) -> BoxFuture<'static, Result<Arc<dyn AcpBackend>>>
        + Send
        + Sync,
>;

#[cfg(unix)]
type DiskStamp = (SystemTime, u64, u64);
#[cfg(not(unix))]
type DiskStamp = (SystemTime, u64);

fn read_config_disk_stamp() -> Option<DiskStamp> {
    let meta = std::fs::metadata(config_path()).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.modified().ok()?, meta.len(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        Some((meta.modified().ok()?, meta.len()))
    }
}

pub(crate) struct AccountPool {
    pub(crate) config: Arc<RwLock<PluginConfig>>,
    config_write_lock: Mutex<()>,
    config_disk_stamp: Mutex<Option<DiskStamp>>,
    pub(crate) acp: Mutex<Option<ActiveBackend>>,
    next_backend_gen: AtomicU64,
    backend_warmed: AtomicBool,
    connector: BackendConnector,
    pub(crate) account_health: Mutex<AccountHealthTracker>,
    pub(crate) account_op_lock: Mutex<()>,
    pub(crate) persist_config: bool,
    pub(crate) use_cli_oauth_login: bool,
    permission_broker: Arc<HostPermissionBroker>,
    outbound_tx: mpsc::UnboundedSender<OutboundEvent>,
}

impl AccountPool {
    pub(crate) fn new(
        mut config: PluginConfig,
        outbound_tx: mpsc::UnboundedSender<OutboundEvent>,
        connector: BackendConnector,
        persist_config: bool,
        use_cli_oauth_login: bool,
    ) -> Self {
        config.normalize_accounts();
        let initial_stamp = if persist_config {
            sweep_stale_pending_account_dirs();
            read_config_disk_stamp()
        } else {
            None
        };
        let permission_broker = HostPermissionBroker::new(outbound_tx.clone());
        Self {
            config: Arc::new(RwLock::new(config)),
            config_write_lock: Mutex::new(()),
            config_disk_stamp: Mutex::new(initial_stamp),
            acp: Mutex::new(None),
            next_backend_gen: AtomicU64::new(1),
            backend_warmed: AtomicBool::new(false),
            connector,
            account_health: Mutex::new(AccountHealthTracker::default()),
            account_op_lock: Mutex::new(()),
            persist_config,
            use_cli_oauth_login,
            permission_broker,
            outbound_tx,
        }
    }

    pub(crate) fn health_mutex(&self) -> &Mutex<AccountHealthTracker> {
        &self.account_health
    }

    pub(crate) async fn snapshot_config(&self) -> PluginConfig {
        self.config.read().await.clone()
    }

    pub(crate) async fn active_account_id(&self) -> String {
        self.config.read().await.active_account.clone()
    }

    pub(crate) fn try_claim_warmup(&self) -> bool {
        self.backend_warmed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub(crate) fn mark_warmed(&self, warmed: bool) {
        self.backend_warmed.store(warmed, Ordering::SeqCst);
    }

    fn last_issued_generation(&self) -> u64 {
        self.next_backend_gen
            .load(Ordering::SeqCst)
            .saturating_sub(1)
    }

    pub(crate) async fn backend_matches(
        &self,
        account_id: &str,
        generation: u64,
        backend: &Arc<dyn AcpBackend>,
    ) -> bool {
        self.acp.lock().await.as_ref().is_some_and(|a| {
            a.account_id == account_id
                && a.generation == generation
                && Arc::ptr_eq(&a.backend, backend)
        })
    }

    pub(crate) async fn active_backend_for_account(
        &self,
        account_id: &str,
    ) -> Option<(u64, Arc<dyn AcpBackend>)> {
        self.acp
            .lock()
            .await
            .as_ref()
            .filter(|active| active.account_id == account_id)
            .map(|active| (active.generation, Arc::clone(&active.backend)))
    }

    #[cfg(test)]
    pub(crate) async fn has_active_backend(&self) -> bool {
        self.acp.lock().await.is_some()
    }

    pub(crate) async fn reply_permission(&self, permission_id: &str, allowed: bool) {
        self.permission_broker.reply(permission_id, allowed).await;
    }

    /// Serialize config updates without holding `self.config.write()` across blocking disk I/O
    /// or `ConfigFileLock` retries. Readers continue unobstructed while disk I/O runs on Tokio's
    /// blocking pool.
    pub(crate) async fn mutate_config<T, F>(&self, mutate: F) -> Result<T>
    where
        F: FnOnce(&mut PluginConfig) -> Result<T>,
    {
        let _write_guard = self.config_write_lock.lock().await;
        if !self.persist_config {
            let mut cfg = self.config.write().await;
            return mutate(&mut cfg);
        }

        let fallback = self.config.read().await.clone();
        let (lock, mut disk_cfg) =
            tokio::task::spawn_blocking(move || -> Result<(ConfigFileLock, PluginConfig)> {
                let lock = ConfigFileLock::acquire()?;
                let disk_cfg = PluginConfig::load_on_disk_for_update(&fallback);
                Ok((lock, disk_cfg))
            })
            .await
            .context("config load worker panicked")??;

        let result = match mutate(&mut disk_cfg) {
            Ok(res) => res,
            Err(err) => {
                let _ = tokio::task::spawn_blocking(move || drop(lock)).await;
                return Err(err);
            }
        };

        let cfg_to_save = disk_cfg.clone();
        let saved_stamp = tokio::task::spawn_blocking(move || -> Result<Option<DiskStamp>> {
            let _lock = lock;
            cfg_to_save.save_on_disk()?;
            Ok(read_config_disk_stamp())
        })
        .await
        .context("config save worker panicked")??;

        *self.config.write().await = disk_cfg;
        *self.config_disk_stamp.lock().await = saved_stamp;
        Ok(result)
    }

    pub(crate) async fn sync_probes_metadata<'a>(
        &self,
        probes: impl IntoIterator<Item = (&'a str, &'a AccountAuthProbe)> + Clone,
    ) {
        let needs_update = {
            let cfg = self.config.read().await;
            probes.clone().into_iter().any(|(id, probe)| {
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
                    for (id, probe) in probes {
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

    pub(crate) async fn sync_probe_metadata(&self, account_id: &str, probe: &AccountAuthProbe) {
        self.sync_probes_metadata(std::iter::once((account_id, probe)))
            .await;
    }

    pub(crate) async fn persist_account_tier_if_changed(&self, account_id: &str, tier: String) {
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

    pub(crate) async fn update_config(
        &self,
        patch: ConfigPatch,
        sessions: &impl SessionLifecycle,
    ) -> Result<PluginConfig> {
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
                if let Some(secs) = patch.idle_stall_timeout_secs {
                    cfg.idle_stall_timeout_secs = clamp_idle_stall_timeout_secs(secs);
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
            sessions.set_tool_timeout_secs(secs);
        }
        if restart_acp {
            // Switching tool_mode or isolation profile requires respawning `agy acp` with the new
            // `--gemini-dir` PreToolUse hook profile and resetting sessions cleanly.
            self.reset_acp_backend(sessions).await;
        }
        Ok(updated)
    }

    pub(crate) async fn ensure_acp_with_account(
        &self,
        sessions: &impl SessionLifecycle,
    ) -> Result<ConnectedBackend> {
        for _attempt in 0..3 {
            self.reload_config_from_disk_if_changed().await;
            let cfg_snapshot = self.config.read().await.clone();
            let desired_account = cfg_snapshot.active_account.clone();

            let mut guard = self.acp.lock().await;
            let mut stale_active: Option<ActiveBackend> = None;

            if let Some(active) = guard.as_ref() {
                if active.account_id == desired_account && active.backend.is_alive().await {
                    return Ok(ConnectedBackend {
                        account_id: active.account_id.clone(),
                        generation: active.generation,
                        backend: Arc::clone(&active.backend),
                    });
                }
                if active.account_id != desired_account {
                    info!(
                        from = %active.account_id,
                        to = %desired_account,
                        "active account changed; respawning agy acp backend"
                    );
                } else {
                    warn!("existing agy acp process is no longer alive; reconnecting");
                }
                stale_active = guard.take();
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
                if let Some(old) = stale_active {
                    sessions.teardown_sessions_for_generation(old.generation).await;
                    old.backend.shutdown().await;
                }
                backend.shutdown().await;
                continue;
            }

            let generation = self.next_backend_gen.fetch_add(1, Ordering::SeqCst);
            *guard = Some(ActiveBackend {
                account_id: desired_account.clone(),
                generation,
                backend: Arc::clone(&backend),
            });
            self.backend_warmed.store(false, Ordering::SeqCst);
            drop(guard);

            if let Some(old) = stale_active {
                // Clean up ONLY sessions from the replaced generation so concurrent turns that
                // already obtained `generation` never have their brand-new sessions torn down.
                sessions.teardown_sessions_for_generation(old.generation).await;
                old.backend.shutdown().await;
            }
            return Ok(ConnectedBackend {
                account_id: desired_account,
                generation,
                backend,
            });
        }

        anyhow::bail!("Active account changed repeatedly while connecting ACP backend")
    }

    pub(crate) async fn reset_acp_backend(&self, sessions: &impl SessionLifecycle) {
        self.reset_acp_backend_with_cancel(sessions, true).await;
    }

    pub(crate) async fn reset_acp_backend_for_failover(&self, sessions: &impl SessionLifecycle) {
        self.reset_acp_backend_with_cancel(sessions, false).await;
    }

    async fn reset_acp_backend_with_cancel(
        &self,
        sessions: &impl SessionLifecycle,
        cancel_turns: bool,
    ) {
        if cancel_turns {
            sessions.cancel_all_turns().await;
            self.permission_broker.cancel_all().await;
        }
        let (old_active, max_gen) = {
            let mut guard = self.acp.lock().await;
            self.backend_warmed.store(false, Ordering::SeqCst);
            let old = guard.take();
            let max_gen = old
                .as_ref()
                .map(|a| a.generation)
                .unwrap_or_else(|| self.last_issued_generation());
            (old, max_gen)
        };

        // Immediately remove and unregister ONLY sessions from `<= max_gen` (without waiting on any
        // `ManagedSession` mutex or sending pointless `session/close` RPCs to a process about to be
        // killed), then shut down `old_active` so concurrent turns wake up in microseconds and
        // never lose brand-new sessions created on `> max_gen`.
        if max_gen > 0 {
            sessions.teardown_sessions_up_to_generation(max_gen).await;
        }
        if let Some(active) = old_active {
            active.backend.shutdown().await;
        }
    }

    /// Tear down and replace the cached ACP backend only if it is still the exact same instance
    /// (used by crash recovery, stall watchdog, and hard-cancel escalation so dead/wedged `agy acp`
    /// processes are replaced without clobbering a freshly reconnected backend).
    pub(crate) async fn reset_acp_backend_if_same(
        &self,
        sessions: &impl SessionLifecycle,
        account_id: &str,
        generation: u64,
        backend: &Arc<dyn AcpBackend>,
    ) {
        let old_backend = {
            let mut guard = self.acp.lock().await;
            match guard.as_ref() {
                Some(a)
                    if a.account_id == account_id
                        && a.generation == generation
                        && Arc::ptr_eq(&a.backend, backend) =>
                {
                    self.backend_warmed.store(false, Ordering::SeqCst);
                    guard.take().map(|a| a.backend)
                }
                _ => None,
            }
        };

        // Always tear down orphaned sessions belonging ONLY to this exact generation (safe no-op
        // for any newer backend generation already installed).
        sessions.teardown_sessions_for_generation(generation).await;
        if let Some(old) = old_backend {
            old.shutdown().await;
        }
    }

    pub(crate) fn emit_account_switched(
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

    pub(crate) async fn reload_config_from_disk_if_persisted(&self) {
        if !self.persist_config {
            return;
        }
        let _write_guard = self.config_write_lock.lock().await;
        let fallback = self.config.read().await.clone();
        if let Ok((disk_cfg, stamp)) = tokio::task::spawn_blocking(move || {
            let cfg = PluginConfig::load_on_disk_for_update(&fallback);
            let stamp = read_config_disk_stamp();
            (cfg, stamp)
        })
        .await
        {
            let prev_active = self.config.read().await.active_account.clone();
            let next_active = disk_cfg.active_account.clone();
            *self.config.write().await = disk_cfg;
            *self.config_disk_stamp.lock().await = stamp;
            if next_active != prev_active {
                self.account_health.lock().await.clear(&next_active);
            }
        }
    }

    /// Lightweight disk-change check (single `stat`) so external switches made via CLI
    /// (`agyrs-omp account use ...`) or another OMP window take effect on the very next turn,
    /// usage probe, or account list without re-reading `config.json` on hot turns.
    pub(crate) async fn reload_config_from_disk_if_changed(&self) {
        if !self.persist_config {
            return;
        }
        let current_stamp = read_config_disk_stamp();
        if current_stamp == *self.config_disk_stamp.lock().await {
            return;
        }
        self.reload_config_from_disk_if_persisted().await;
    }

    /// Single-flight automatic failover from `failed_account_id` to the next eligible enabled account.
    ///
    /// If a concurrent turn (or another process on disk) already switched away from
    /// `failed_account_id` to an untried account, adopts that new account without double-failing
    /// over or emitting duplicate switch events.
    pub(crate) async fn failover_to_next_account(
        &self,
        failed_account_id: &str,
        reason: FailoverReason,
        err_msg: &str,
        tried: &HashSet<String>,
        sessions: &impl SessionLifecycle,
    ) -> Option<String> {
        let _guard = self.account_op_lock.lock().await;
        self.reload_config_from_disk_if_persisted().await;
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

        if live_active != failed_account_id && !tried.contains(&live_active) {
            let mut health = self.account_health.lock().await;
            if health.cooldown_remaining_secs(failed_account_id, now) == 0 {
                health.record_failure(failed_account_id, reason, err_msg, cooldown_default, now);
            }
            return Some(live_active);
        }

        let (cooldown_secs, next_id) = {
            let mut health = self.account_health.lock().await;
            health.record_failure_and_pick_next(
                crate::accounts::AccountFailure {
                    account_id: failed_account_id,
                    reason,
                    err_msg,
                    default_cooldown_secs: cooldown_default,
                },
                &accounts,
                tried,
                now,
            )
        };
        let next_id = next_id?;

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

        self.reset_acp_backend_for_failover(sessions).await;
        self.emit_account_switched(
            failed_account_id,
            &next_id,
            reason.label(),
            true,
            Some(cooldown_secs),
        );

        Some(next_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::client::PromptStream;
    use crate::acp::protocol::{ConfigOption, InitializeResult, McpHttpServer, SessionNewResult};
    use serde_json::{Value, json};
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct StubSessionLifecycle {
        cancel_calls: AtomicUsize,
        teardown_up_to_gen_calls: Mutex<Vec<u64>>,
        teardown_gen_calls: Mutex<Vec<u64>>,
        tool_timeout_secs: AtomicUsize,
    }

    impl SessionLifecycle for StubSessionLifecycle {
        async fn cancel_all_turns(&self) {
            self.cancel_calls.fetch_add(1, Ordering::SeqCst);
        }

        async fn teardown_sessions_up_to_generation(&self, max_generation: u64) {
            self.teardown_up_to_gen_calls
                .lock()
                .await
                .push(max_generation);
        }

        async fn teardown_sessions_for_generation(&self, generation: u64) {
            self.teardown_gen_calls.lock().await.push(generation);
        }

        fn set_tool_timeout_secs(&self, secs: u64) {
            self.tool_timeout_secs
                .store(secs as usize, Ordering::SeqCst);
        }
    }

    struct DummyBackend {
        init: InitializeResult,
        shutdown_calls: AtomicUsize,
    }

    impl DummyBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                init: InitializeResult {
                    protocol_version: 1,
                    agent_capabilities: json!({}),
                    agent_info: None,
                    auth_methods: vec![],
                },
                shutdown_calls: AtomicUsize::new(0),
            })
        }
    }

    impl AcpBackend for DummyBackend {
        fn init_info(&self) -> &InitializeResult {
            &self.init
        }
        fn is_alive(&self) -> BoxFuture<'_, bool> {
            Box::pin(async { true })
        }
        fn shutdown(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.shutdown_calls.fetch_add(1, Ordering::SeqCst);
            })
        }
        fn session_new<'a>(
            &'a self,
            _cwd: &'a Path,
            _mcp_servers: Vec<McpHttpServer>,
            _system_prompt_append: Option<&'a str>,
        ) -> BoxFuture<'a, Result<SessionNewResult>> {
            Box::pin(async { anyhow::bail!("unused") })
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
            let (_tx, rx) = mpsc::unbounded_channel();
            let (_dtx, drx) = oneshot::channel();
            PromptStream::from_channels(rx, drx, None)
        }
        fn session_cancel(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }
        fn session_close<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn authenticate<'a>(&'a self, _method_id: &'a str) -> BoxFuture<'a, Result<Value>> {
            Box::pin(async { anyhow::bail!("auth failed") })
        }
        fn logout(&self) -> BoxFuture<'_, Result<Value>> {
            Box::pin(async { Ok(json!({})) })
        }
    }

    fn make_pool(cfg: PluginConfig, backend: Arc<DummyBackend>) -> (AccountPool, mpsc::UnboundedReceiver<OutboundEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let connector: BackendConnector = Arc::new(move |_cfg, _perm| {
            let b = Arc::clone(&backend);
            Box::pin(async move { Ok(b as Arc<dyn AcpBackend>) })
        });
        let pool = AccountPool::new(cfg, tx, connector, false, false);
        (pool, rx)
    }

    #[tokio::test]
    async fn failover_records_cooldown_and_switches_atomically() {
        let mut cfg = PluginConfig::default();
        cfg.add_account("work").unwrap();
        let backend = DummyBackend::new();
        let (pool, mut rx) = make_pool(cfg, backend);
        let sessions = StubSessionLifecycle::default();

        let tried = HashSet::from(["default".to_string()]);
        let next = pool
            .failover_to_next_account(
                "default",
                FailoverReason::QuotaOrRateLimit,
                "429 quota",
                &tried,
                &sessions,
            )
            .await;

        assert_eq!(next.as_deref(), Some("work"));
        assert_eq!(pool.active_account_id().await, "work");
        assert!(
            pool.health_mutex()
                .lock()
                .await
                .snapshot("default", Instant::now())
                .cooldown_remaining_secs
                > 0
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(OutboundEvent::AccountSwitched { ref from, ref to, automatic: true, .. })
                if from == "default" && to == "work"
        ));
    }

    #[tokio::test]
    async fn failed_login_does_not_clear_existing_cooldown() {
        let cfg = PluginConfig::default();
        let backend = DummyBackend::new();
        let (pool, _rx) = make_pool(cfg, backend);
        let sessions = StubSessionLifecycle::default();

        pool.health_mutex().lock().await.record_failure(
            "default",
            FailoverReason::QuotaOrRateLimit,
            "429",
            120,
            Instant::now(),
        );

        let err = pool.login_account(Some("default"), "oauth-personal", &sessions).await;
        assert!(err.is_err());
        assert!(
            pool.health_mutex()
                .lock()
                .await
                .snapshot("default", Instant::now())
                .cooldown_remaining_secs
                > 0,
            "failed login must not prematurely clear cooldown health"
        );
    }

    #[tokio::test]
    async fn reset_acp_backend_if_same_cleans_orphans_without_clobbering_newer_backend() {
        let cfg = PluginConfig::default();
        let b1 = DummyBackend::new();
        let b2 = DummyBackend::new();
        let (pool, _rx) = make_pool(cfg, Arc::clone(&b1));
        let sessions = StubSessionLifecycle::default();

        let b1_dyn: Arc<dyn AcpBackend> = Arc::clone(&b1) as Arc<dyn AcpBackend>;
        let b2_dyn: Arc<dyn AcpBackend> = Arc::clone(&b2) as Arc<dyn AcpBackend>;

        // Install b2 (gen 2) as active backend; calling reset_acp_backend_if_same(b1, gen 1) must
        // NOT clobber b2, and only tears down orphaned sessions from gen 1.
        *pool.acp.lock().await = Some(ActiveBackend {
            account_id: "default".to_string(),
            generation: 2,
            backend: Arc::clone(&b2_dyn),
        });
        pool.reset_acp_backend_if_same(&sessions, "default", 1, &b1_dyn)
            .await;
        assert!(pool.has_active_backend().await);
        assert_eq!(sessions.teardown_gen_calls.lock().await.as_slice(), &[1]);
        assert_eq!(b2.shutdown_calls.load(Ordering::SeqCst), 0);

        // Matching backend (gen 2) is shut down and its generation is torn down.
        pool.reset_acp_backend_if_same(&sessions, "default", 2, &b2_dyn)
            .await;
        assert!(!pool.has_active_backend().await);
        assert_eq!(b2.shutdown_calls.load(Ordering::SeqCst), 1);
        assert_eq!(sessions.teardown_gen_calls.lock().await.as_slice(), &[1, 2]);
    }

    #[tokio::test]
    async fn manual_switch_to_same_account_still_resets_stale_backend_and_clears_cooldown() {
        let mut cfg = PluginConfig::default();
        cfg.add_account("work").unwrap();
        let backend = DummyBackend::new();
        let (pool, mut rx) = make_pool(cfg, Arc::clone(&backend));
        let sessions = StubSessionLifecycle::default();

        // Populate a live backend and a cooldown on "default".
        *pool.acp.lock().await = Some(ActiveBackend {
            account_id: "default".to_string(),
            generation: 1,
            backend: Arc::clone(&backend) as Arc<dyn AcpBackend>,
        });
        pool.health_mutex().lock().await.record_failure(
            "default",
            FailoverReason::QuotaOrRateLimit,
            "429",
            300,
            Instant::now(),
        );

        let res = pool.switch_account("default", &sessions).await.unwrap();
        assert_eq!(res["activeAccount"], "default");
        assert_eq!(res["switched"], false);
        assert!(!pool.has_active_backend().await);
        assert_eq!(backend.shutdown_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            pool.health_mutex()
                .lock()
                .await
                .cooldown_remaining_secs("default", Instant::now()),
            0
        );
        assert!(rx.try_recv().is_err());

        // If the running backend belonged to a DIFFERENT account than config.active_account,
        // switching to "default" must report switched=true and emit AccountSwitched.
        *pool.acp.lock().await = Some(ActiveBackend {
            account_id: "work".to_string(),
            generation: 2,
            backend: Arc::clone(&backend) as Arc<dyn AcpBackend>,
        });
        let res2 = pool.switch_account("default", &sessions).await.unwrap();
        assert_eq!(res2["switched"], true);
        assert_eq!(res2["from"], "work");
        assert_eq!(backend.shutdown_calls.load(Ordering::SeqCst), 2);
        assert!(matches!(
            rx.try_recv(),
            Ok(OutboundEvent::AccountSwitched { ref from, ref to, automatic: false, .. })
                if from == "work" && to == "default"
        ));
    }
}
