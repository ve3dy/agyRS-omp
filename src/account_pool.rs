use crate::accounts::{
    AccountHealthTracker, AccountProfile, FailoverReason, account_root_dir, accounts_root_dir,
    derive_account_id_from_email, ensure_account_home_dir, probe_account_status,
    probe_account_usage, run_browser_oauth_login, run_browser_oauth_login_in_home, run_cli_logout,
    sweep_stale_pending_account_dirs, validate_account_id,
};
use crate::acp::client::{AcpBackend, BoxFuture, PermissionHandler};
use crate::acp::protocol::PermissionOutcome;
use crate::config::{
    PermissionMode, PluginConfig, ToolMode, clamp_idle_stall_timeout_secs,
    purge_isolated_account_tokens,
};
use crate::fs_util::{move_staged_account_dir, remove_dir_all_resilient};
use crate::permissions::{PermissionDecision, PermissionPolicy};
use crate::runtime::{ConfigPatch, HostPermissionBroker, OutboundEvent};
use crate::session_driver::SessionDriver;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::{Mutex, RwLock, mpsc};
use tracing::{info, warn};
use uuid::Uuid;

pub(crate) struct ActiveBackend {
    pub(crate) account_id: String,
    pub(crate) backend: Arc<dyn AcpBackend>,
}

pub(crate) type BackendConnector = Arc<
    dyn Fn(PluginConfig, PermissionHandler) -> BoxFuture<'static, Result<Arc<dyn AcpBackend>>>
        + Send
        + Sync,
>;

pub(crate) struct AccountPool {
    config: Arc<RwLock<PluginConfig>>,
    acp: Mutex<Option<ActiveBackend>>,
    backend_warmed: AtomicBool,
    connector: BackendConnector,
    account_health: Mutex<AccountHealthTracker>,
    account_op_lock: Mutex<()>,
    persist_config: bool,
    use_cli_oauth_login: bool,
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
        if persist_config {
            sweep_stale_pending_account_dirs();
        }
        let permission_broker = HostPermissionBroker::new(outbound_tx.clone());
        Self {
            config: Arc::new(RwLock::new(config)),
            acp: Mutex::new(None),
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

    pub(crate) async fn backend_matches(
        &self,
        account_id: &str,
        backend: &Arc<dyn AcpBackend>,
    ) -> bool {
        self.acp
            .lock()
            .await
            .as_ref()
            .is_some_and(|a| a.account_id == account_id && Arc::ptr_eq(&a.backend, backend))
    }

    pub(crate) async fn active_backend_for_account(
        &self,
        account_id: &str,
    ) -> Option<Arc<dyn AcpBackend>> {
        self.acp
            .lock()
            .await
            .as_ref()
            .filter(|active| active.account_id == account_id)
            .map(|active| Arc::clone(&active.backend))
    }

    #[cfg(test)]
    pub(crate) async fn has_active_backend(&self) -> bool {
        self.acp.lock().await.is_some()
    }

    pub(crate) async fn reply_permission(&self, permission_id: &str, allowed: bool) {
        self.permission_broker.reply(permission_id, allowed).await;
    }

    pub(crate) async fn cancel_all_permissions(&self) {
        self.permission_broker.cancel_all().await;
    }

    pub(crate) async fn mutate_config<T, F>(&self, mutate: F) -> Result<T>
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
        session_driver: &SessionDriver,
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
            session_driver.set_tool_timeout_secs(secs);
        }
        if restart_acp {
            // Switching tool_mode or isolation profile requires respawning `agy acp` with the new
            // `--gemini-dir` PreToolUse hook profile and resetting sessions cleanly.
            self.reset_acp_backend(session_driver).await;
        }
        Ok(updated)
    }

    pub(crate) async fn ensure_acp_with_account(
        &self,
        session_driver: &SessionDriver,
    ) -> Result<(String, Arc<dyn AcpBackend>)> {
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
                    session_driver.teardown_all_sessions(None).await;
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
                session_driver.teardown_all_sessions(None).await;
            }
            return Ok((desired_account, backend));
        }

        anyhow::bail!("Active account changed repeatedly while connecting ACP backend")
    }

    pub(crate) async fn reset_acp_backend(&self, session_driver: &SessionDriver) {
        self.reset_acp_backend_with_cancel(session_driver, true)
            .await;
    }

    pub(crate) async fn reset_acp_backend_for_failover(&self, session_driver: &SessionDriver) {
        self.reset_acp_backend_with_cancel(session_driver, false)
            .await;
    }

    pub(crate) async fn reset_acp_backend_with_cancel(
        &self,
        session_driver: &SessionDriver,
        cancel_turns: bool,
    ) {
        if cancel_turns {
            session_driver.cancel_all_turns().await;
            self.permission_broker.cancel_all().await;
        }
        let old_active = self.acp.lock().await.take();
        self.backend_warmed.store(false, Ordering::SeqCst);

        // During auto-failover (`cancel_turns == false`), shut down the old backend FIRST so any
        // concurrent turn holding a `ManagedSession` lock on `old_backend` wakes up immediately
        // instead of blocking failover cleanup.
        if !cancel_turns {
            if let Some(active) = old_active {
                active.backend.shutdown().await;
            }
            session_driver.teardown_all_sessions(None).await;
            return;
        }

        match old_active {
            Some(active) => {
                session_driver
                    .teardown_all_sessions(Some((
                        active.account_id.as_str(),
                        active.backend.as_ref(),
                    )))
                    .await;
                active.backend.shutdown().await;
            }
            None => {
                session_driver.teardown_all_sessions(None).await;
            }
        }
    }

    /// Tear down and replace the cached ACP backend only if it is still the exact same instance
    /// (used by stall watchdog and hard-cancel escalation so wedged `agy acp` processes are replaced
    /// without clobbering a freshly reconnected backend).
    pub(crate) async fn reset_acp_backend_if_same(
        &self,
        session_driver: &SessionDriver,
        account_id: &str,
        backend: &Arc<dyn AcpBackend>,
    ) {
        let old_backend = {
            let mut guard = self.acp.lock().await;
            if guard
                .as_ref()
                .is_some_and(|a| a.account_id == account_id && Arc::ptr_eq(&a.backend, backend))
            {
                self.backend_warmed.store(false, Ordering::SeqCst);
                guard.take().map(|a| a.backend)
            } else {
                None
            }
        };

        if let Some(old) = old_backend {
            old.shutdown().await;
            session_driver
                .teardown_sessions_for_account(account_id, None)
                .await;
        }
    }

    /// List all configured accounts with optional live auth & quota probes plus runtime cooldown health.
    pub(crate) async fn list_accounts(&self, probe_auth: bool, probe_usage: bool) -> Result<Value> {
        let cfg_snap = self.snapshot_config().await;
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

        let cfg_latest = self.snapshot_config().await;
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

    pub(crate) async fn add_account(
        &self,
        raw_id: Option<&str>,
        login_method: Option<&str>,
        session_driver: &SessionDriver,
    ) -> Result<Value> {
        let explicit_id = raw_id.map(str::trim).filter(|s| !s.is_empty());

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
                if let Some(id) = &validated_explicit
                    && cfg.accounts.iter().any(|a| a.id == *id)
                {
                    anyhow::bail!("Account '{id}' already exists");
                }
                cfg.resolve_agy_bin()?
            };

            let staging_root =
                accounts_root_dir().join(format!(".pending-{}", Uuid::new_v4().simple()));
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
                let apply_add = |target_cfg: &mut PluginConfig| -> Result<(AccountProfile, String)> {
                    let existing_ids: HashSet<String> =
                        target_cfg.accounts.iter().map(|a| a.id.clone()).collect();
                    let final_id = match validated_explicit.as_ref() {
                        Some(id) => {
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
            self.reset_acp_backend(session_driver).await;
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
                self.reset_acp_backend(session_driver).await;
                self.emit_account_switched(
                    &prev_active,
                    &profile.id,
                    "added and switched",
                    false,
                    None,
                );
            }
            let auth_res = match self
                .login_account_locked(Some(&profile.id), method, session_driver)
                .await
            {
                Ok(res) => res,
                Err(err) => {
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
                    self.reset_acp_backend(session_driver).await;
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

    pub(crate) async fn switch_account(
        &self,
        raw_id: &str,
        session_driver: &SessionDriver,
    ) -> Result<Value> {
        let _op_guard = self.account_op_lock.lock().await;
        self.switch_account_locked(raw_id, session_driver).await
    }

    async fn switch_account_locked(
        &self,
        raw_id: &str,
        session_driver: &SessionDriver,
    ) -> Result<Value> {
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
            self.reset_acp_backend(session_driver).await;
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

    pub(crate) async fn remove_account(
        &self,
        raw_id: &str,
        session_driver: &SessionDriver,
    ) -> Result<Value> {
        let _op_guard = self.account_op_lock.lock().await;
        let norm = validate_account_id(raw_id)?;
        if norm == crate::accounts::DEFAULT_ACCOUNT_ID {
            anyhow::bail!(
                "Cannot remove the built-in '{}' account. You can disable it instead.",
                crate::accounts::DEFAULT_ACCOUNT_ID
            );
        }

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

        if was_active {
            self.reset_acp_backend(session_driver).await;
            self.emit_account_switched(&prev_active, &new_active, "account removed", false, None);
        }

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
                warn!(
                    "Removed account '{}' and purged tokens, but could not delete {}: {err}",
                    removed.id,
                    dir.display()
                );
                cleanup_warning = Some(format!("failed to remove {}: {err}", dir.display()));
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

    pub(crate) async fn set_account_enabled(
        &self,
        raw_id: &str,
        enabled: bool,
        session_driver: &SessionDriver,
    ) -> Result<Value> {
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
            self.reset_acp_backend(session_driver).await;
            self.emit_account_switched(&prev_active, &new_active, "account disabled", false, None);
        }

        Ok(json!({
            "account": acct.id,
            "disabled": acct.disabled,
            "activeAccount": new_active,
        }))
    }

    pub(crate) async fn set_failover_config(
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

    pub(crate) async fn login_account(
        &self,
        raw_id: Option<&str>,
        method: &str,
        session_driver: &SessionDriver,
    ) -> Result<Value> {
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
                self.reset_acp_backend(session_driver).await;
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
        self.login_account_locked(raw_id, method, session_driver)
            .await
    }

    async fn revert_login_switch(&self, prev_active: &str, session_driver: &SessionDriver) {
        let current = self.config.read().await.active_account.clone();
        let _ = self
            .mutate_config(|cfg| {
                let _ = cfg.set_active_account(prev_active);
                Ok(())
            })
            .await;
        self.reset_acp_backend(session_driver).await;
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

    async fn login_account_locked(
        &self,
        raw_id: Option<&str>,
        method: &str,
        session_driver: &SessionDriver,
    ) -> Result<Value> {
        let prev_active = self.config.read().await.active_account.clone();
        let mut switched_for_login = false;
        let expected_id = if let Some(id) = raw_id {
            let norm = validate_account_id(id)?;
            if prev_active != norm {
                self.switch_account_locked(&norm, session_driver).await?;
                switched_for_login = true;
            }
            Some(norm)
        } else {
            None
        };

        let (account_id, backend) = match self.ensure_acp_with_account(session_driver).await {
            Ok(pair) => pair,
            Err(err) => {
                if switched_for_login {
                    self.revert_login_switch(&prev_active, session_driver).await;
                }
                return Err(err);
            }
        };
        if let Some(want) = &expected_id
            && &account_id != want
        {
            if switched_for_login {
                self.revert_login_switch(&prev_active, session_driver).await;
            }
            anyhow::bail!(
                "Active account changed to '{account_id}' before authenticating '{want}'; aborting login"
            );
        }
        let res = match backend.authenticate(method).await {
            Ok(r) => r,
            Err(err) => {
                if switched_for_login {
                    self.revert_login_switch(&prev_active, session_driver).await;
                }
                return Err(err);
            }
        };
        self.account_health.lock().await.clear(&account_id);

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
                            self.revert_login_switch(&prev_active, session_driver).await;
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

    pub(crate) async fn logout_account(
        &self,
        raw_id: Option<&str>,
        session_driver: &SessionDriver,
    ) -> Result<Value> {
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
            self.reset_acp_backend(session_driver).await;
        } else if is_active {
            self.reset_acp_backend(session_driver).await;
        }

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

    pub(crate) async fn probe_usage(&self, raw_id: Option<&str>) -> Result<Value> {
        let cfg = self.snapshot_config().await;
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
    pub(crate) async fn failover_to_next_account(
        &self,
        failed_account_id: &str,
        reason: FailoverReason,
        err_msg: &str,
        tried: &HashSet<String>,
        session_driver: &SessionDriver,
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

        self.reset_acp_backend_for_failover(session_driver).await;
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
