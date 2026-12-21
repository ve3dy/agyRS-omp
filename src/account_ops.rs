use crate::account_fs::{
    move_staged_account_dir, purge_account_tokens, purge_isolated_account_tokens,
};
use crate::account_pool::{AccountPool, SessionLifecycle};
use crate::account_probe::{
    build_account_list_row, build_account_usage_row, probe_accounts_concurrent,
};
use crate::accounts::{
    AccountAuthProbe, AccountProfile, account_root_dir, accounts_root_dir,
    derive_account_id_from_email, ensure_account_home_dir, probe_account_status,
    run_browser_oauth_login, run_browser_oauth_login_in_home, run_cli_logout, validate_account_id,
};
use crate::config::PluginConfig;
use crate::fs_util::remove_dir_all_resilient;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;
use tracing::warn;
use uuid::Uuid;

impl AccountPool {
    /// List all configured accounts with optional live auth & quota probes plus runtime cooldown health.
    pub(crate) async fn list_accounts(&self, probe_auth: bool, probe_usage: bool) -> Result<Value> {
        self.reload_config_from_disk_if_changed().await;
        let cfg_snap = self.snapshot_config().await;
        let agy_bin = cfg_snap.resolve_agy_bin().ok();
        let now = Instant::now();

        let probed = probe_accounts_concurrent(
            agy_bin.as_deref(),
            &cfg_snap.accounts,
            probe_auth,
            probe_usage,
        )
        .await;

        if probe_auth {
            let auth_pairs: Vec<(&str, &AccountAuthProbe)> = probed
                .iter()
                .filter_map(|r| r.auth.as_ref().map(|p| (r.account.id.as_str(), p)))
                .collect();
            if !auth_pairs.is_empty() {
                {
                    let mut health = self.account_health.lock().await;
                    for (id, probe) in &auth_pairs {
                        if probe.signed_in {
                            health.clear_if_auth_failure(id);
                        }
                    }
                }
                self.sync_probes_metadata(auth_pairs).await;
            }
        }

        let cfg_latest = self.snapshot_config().await;
        let health = self.account_health.lock().await;
        let mut items = Vec::with_capacity(cfg_latest.accounts.len());
        for acct in &cfg_latest.accounts {
            let probe_res = probed.iter().find(|r| r.account.id == acct.id);
            let h = health.snapshot(&acct.id, now);
            items.push(build_account_list_row(
                acct,
                &cfg_latest.active_account,
                probe_res.and_then(|r| r.auth.as_ref()),
                probe_res.and_then(|r| r.usage.as_ref()),
                Some(&h),
            )?);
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
        sessions: &impl SessionLifecycle,
    ) -> Result<Value> {
        let explicit_id = raw_id.map(str::trim).filter(|s| !s.is_empty());

        if let Some(method) = login_method
            && self.use_cli_oauth_login
            && method == "oauth-personal"
        {
            return self
                .add_account_cli_oauth(explicit_id, method, sessions)
                .await;
        }

        let _op_guard = self.account_op_lock.lock().await;
        self.reload_config_from_disk_if_persisted().await;
        let chosen_id = {
            let cfg = self.config.read().await;
            match explicit_id {
                Some(id) => {
                    let norm = validate_account_id(id)?;
                    if cfg.accounts.iter().any(|a| a.id == norm) {
                        anyhow::bail!("Account '{norm}' already exists");
                    }
                    norm
                }
                None => {
                    let existing_ids: HashSet<String> =
                        cfg.accounts.iter().map(|a| a.id.clone()).collect();
                    derive_account_id_from_email(None, &existing_ids)
                }
            }
        };

        let created_dir = if self.persist_config {
            let id_for_fs = chosen_id.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let root = account_root_dir(&id_for_fs);
                if root.exists() {
                    remove_dir_all_resilient(&root).with_context(|| {
                        format!(
                            "failed to clear leftover directory {} before creating new account",
                            root.display()
                        )
                    })?;
                }
                ensure_account_home_dir(&id_for_fs)?;
                Ok(())
            })
            .await
            .context("account dir setup worker panicked")??;
            true
        } else {
            false
        };

        let (profile, prev_active) = match self
            .mutate_config(|cfg| {
                let prev = cfg.active_account.clone();
                let profile = cfg.add_account(&chosen_id)?;
                if login_method.is_some() {
                    cfg.set_active_account(&profile.id)?;
                }
                Ok((profile, prev))
            })
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                if created_dir {
                    let root = account_root_dir(&chosen_id);
                    let _ = tokio::task::spawn_blocking(move || remove_dir_all_resilient(&root))
                        .await;
                }
                return Err(err);
            }
        };

        if let Some(method) = login_method {
            if prev_active != profile.id {
                self.reset_acp_backend(sessions).await;
                self.emit_account_switched(
                    &prev_active,
                    &profile.id,
                    "added and switched",
                    false,
                    None,
                );
            }
            let auth_res = match self
                .login_account_locked(Some(&profile.id), method, sessions)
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
                    self.reset_acp_backend(sessions).await;
                    if self.persist_config && profile.isolated_home {
                        let dir = account_root_dir(&profile.id);
                        let _ =
                            tokio::task::spawn_blocking(move || remove_dir_all_resilient(&dir))
                                .await;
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

    async fn add_account_cli_oauth(
        &self,
        explicit_id: Option<&str>,
        method: &str,
        sessions: &impl SessionLifecycle,
    ) -> Result<Value> {
        let validated_explicit = match explicit_id {
            Some(id) => Some(validate_account_id(id)?),
            None => None,
        };
        self.reload_config_from_disk_if_changed().await;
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
                let cleanup = staging_root.clone();
                let _ =
                    tokio::task::spawn_blocking(move || remove_dir_all_resilient(&cleanup)).await;
                return Err(err);
            }
        };

        let (profile, prev_active) = {
            let _op_guard = self.account_op_lock.lock().await;
            self.reload_config_from_disk_if_persisted().await;
            let (final_id, app_data_dir) = {
                let cfg = self.config.read().await;
                let existing_ids: HashSet<String> =
                    cfg.accounts.iter().map(|a| a.id.clone()).collect();
                let id = match validated_explicit.as_ref() {
                    Some(id) => {
                        if existing_ids.contains(id) {
                            let cleanup = staging_root.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                remove_dir_all_resilient(&cleanup)
                            })
                            .await;
                            anyhow::bail!("Account '{id}' already exists");
                        }
                        id.clone()
                    }
                    None => derive_account_id_from_email(probe.email.as_deref(), &existing_ids),
                };
                (id, cfg.app_data_dir.clone())
            };

            let final_root = account_root_dir(&final_id);
            if self.persist_config {
                let src = staging_root.clone();
                let dst = final_root.clone();
                let app_dir = app_data_dir.clone();
                if let Err(err) = tokio::task::spawn_blocking(move || {
                    move_staged_account_dir(&src, &dst, app_dir.as_deref())
                })
                .await
                .context("staged account move worker panicked")
                .and_then(|r| r)
                {
                    let cleanup = staging_root.clone();
                    let _ =
                        tokio::task::spawn_blocking(move || remove_dir_all_resilient(&cleanup))
                            .await;
                    return Err(err);
                }
            } else {
                let cleanup = staging_root.clone();
                let _ =
                    tokio::task::spawn_blocking(move || remove_dir_all_resilient(&cleanup)).await;
            }

            let res = self
                .mutate_config(|target_cfg| {
                    let prev = target_cfg.active_account.clone();
                    let mut profile = target_cfg.add_account(&final_id)?;
                    if probe.email.is_some() {
                        target_cfg.update_account_metadata(&profile.id, probe.email.clone(), None);
                        profile.email = probe.email.clone();
                    }
                    target_cfg.set_active_account(&profile.id)?;
                    Ok((profile, prev))
                })
                .await;

            match res {
                Ok(pair) => pair,
                Err(err) => {
                    if self.persist_config {
                        let rollback = final_root.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            remove_dir_all_resilient(&rollback)
                        })
                        .await;
                    }
                    return Err(err);
                }
            }
        };

        self.account_health.lock().await.clear(&profile.id);
        self.reset_acp_backend(sessions).await;
        if prev_active != profile.id {
            self.emit_account_switched(
                &prev_active,
                &profile.id,
                "added and switched",
                false,
                None,
            );
        }

        Ok(json!({
            "added": true,
            "account": profile.id,
            "activeAccount": profile.id,
            "email": profile.email,
            "signedIn": probe.signed_in,
            "method": method,
        }))
    }

    pub(crate) async fn switch_account(
        &self,
        raw_id: &str,
        sessions: &impl SessionLifecycle,
    ) -> Result<Value> {
        let _op_guard = self.account_op_lock.lock().await;
        self.switch_account_locked(raw_id, sessions).await
    }

    async fn switch_account_locked(
        &self,
        raw_id: &str,
        sessions: &impl SessionLifecycle,
    ) -> Result<Value> {
        let prev_running_account = self
            .acp
            .lock()
            .await
            .as_ref()
            .map(|a| a.account_id.clone());
        let prev_mem_active = self.config.read().await.active_account.clone();
        let (from_disk, target) = self
            .mutate_config(|cfg| {
                let prev = cfg.active_account.clone();
                let target = cfg.set_active_account(raw_id)?;
                Ok((prev, target))
            })
            .await?;

        self.account_health.lock().await.clear(&target.id);
        let effective_from = if from_disk != target.id {
            from_disk
        } else if let Some(running) = prev_running_account
            && running != target.id
        {
            running
        } else if prev_mem_active != target.id {
            prev_mem_active
        } else {
            from_disk
        };
        let changed = effective_from != target.id;

        // Always reset any running ACP backend on an explicit manual switch so re-selecting the
        // active account (e.g. after running `agy login` externally or changing `config.json` from
        // another process) spawns a fresh `agy acp` with freshly synced credentials.
        self.reset_acp_backend(sessions).await;
        if changed {
            self.emit_account_switched(&effective_from, &target.id, "manual switch", false, None);
        }

        Ok(json!({
            "switched": changed,
            "from": effective_from,
            "activeAccount": target.id,
            "email": target.email,
            "tierName": target.tier_name,
        }))
    }

    pub(crate) async fn remove_account(
        &self,
        raw_id: &str,
        sessions: &impl SessionLifecycle,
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
            self.reset_acp_backend(sessions).await;
            self.emit_account_switched(&prev_active, &new_active, "account removed", false, None);
        }

        let mut logout_warning: Option<String> = None;
        let mut cleanup_warning: Option<String> = None;
        if self.persist_config && removed.isolated_home {
            if let Err(err) = run_cli_logout(&cfg_snap, &removed).await {
                logout_warning = Some(format!("{err:#}"));
            }
            let removed_id = removed.id.clone();
            let app_dir = cfg_snap.app_data_dir.clone();
            tokio::task::spawn_blocking(move || {
                purge_isolated_account_tokens(&removed_id, app_dir.as_deref())
            })
            .await
            .context("token purge worker panicked")??;

            let dir = account_root_dir(&removed.id);
            let dir_for_rm = dir.clone();
            let rm_res = tokio::task::spawn_blocking(move || {
                if dir_for_rm.exists() {
                    remove_dir_all_resilient(&dir_for_rm)
                } else {
                    Ok(())
                }
            })
            .await
            .context("account dir removal worker panicked")?;
            if let Err(err) = rm_res {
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
        sessions: &impl SessionLifecycle,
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
            self.reset_acp_backend(sessions).await;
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
        sessions: &impl SessionLifecycle,
    ) -> Result<Value> {
        self.reload_config_from_disk_if_changed().await;
        if self.use_cli_oauth_login && method == "oauth-personal" {
            let (target, agy_bin) = {
                let cfg = self.config.read().await;
                let target = resolve_account(&cfg, raw_id)?;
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

            // Clear cooldown health only after login AND config persistence succeed.
            self.account_health.lock().await.clear(&target.id);

            if is_now_active {
                self.reset_acp_backend(sessions).await;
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
        self.login_account_locked(raw_id, method, sessions).await
    }

    async fn revert_login_switch(&self, prev_active: &str, sessions: &impl SessionLifecycle) {
        let current = self.config.read().await.active_account.clone();
        let _ = self
            .mutate_config(|cfg| {
                let _ = cfg.set_active_account(prev_active);
                Ok(())
            })
            .await;
        self.reset_acp_backend(sessions).await;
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
        sessions: &impl SessionLifecycle,
    ) -> Result<Value> {
        let prev_active = self.config.read().await.active_account.clone();
        let mut switched_for_login = false;
        let expected_id = if let Some(id) = raw_id {
            let norm = validate_account_id(id)?;
            if prev_active != norm {
                self.switch_account_locked(&norm, sessions).await?;
                switched_for_login = true;
            }
            Some(norm)
        } else {
            None
        };

        let login_res: Result<Value> = async {
            let conn = self.ensure_acp_with_account(sessions).await?;
            let account_id = conn.account_id;
            let backend = conn.backend;
            if let Some(want) = &expected_id
                && &account_id != want
            {
                anyhow::bail!(
                    "Active account changed to '{account_id}' before authenticating '{want}'; aborting login"
                );
            }
            let res = backend.authenticate(method).await?;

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

            // Clear health only after authentication and verification succeed.
            self.account_health.lock().await.clear(&account_id);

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
        .await;

        if login_res.is_err() && switched_for_login {
            self.revert_login_switch(&prev_active, sessions).await;
        }
        login_res
    }

    pub(crate) async fn logout_account(
        &self,
        raw_id: Option<&str>,
        sessions: &impl SessionLifecycle,
    ) -> Result<Value> {
        let _op_guard = self.account_op_lock.lock().await;
        self.reload_config_from_disk_if_persisted().await;
        let (target, is_active, cfg_snap) = {
            let cfg = self.config.read().await;
            let target = resolve_account(&cfg, raw_id)?;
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

        let should_reset = running_backend.is_some() || is_active;
        if let Some(backend) = running_backend
            && backend.is_alive().await
        {
            match backend.logout().await {
                Ok(res) => result = res,
                Err(err) => {
                    warn!(account = %target.id, "ACP logout RPC failed: {err:#}");
                    warnings.push(format!("ACP logout failed: {err:#}"));
                }
            }
        }
        if should_reset {
            self.reset_acp_backend(sessions).await;
        }

        if self.persist_config {
            if let Err(err) = run_cli_logout(&cfg_snap, &target).await {
                warn!(account = %target.id, "CLI logout failed: {err:#}");
                warnings.push(format!("CLI logout failed: {err:#}"));
            }
            let target_for_purge = target.clone();
            let app_dir = cfg_snap.app_data_dir.clone();
            tokio::task::spawn_blocking(move || {
                purge_account_tokens(&target_for_purge, app_dir.as_deref())
            })
            .await
            .context("token purge worker panicked")??;
        }

        let _ = self
            .mutate_config(|cfg| {
                cfg.clear_account_metadata(&target.id);
                Ok(())
            })
            .await;
        self.account_health.lock().await.clear(&target.id);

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
        self.reload_config_from_disk_if_changed().await;
        let cfg = self.snapshot_config().await;
        let bin = cfg.resolve_agy_bin()?;
        let targets = match raw_id {
            Some(id) => vec![resolve_account(&cfg, Some(id))?],
            None => cfg.accounts.clone(),
        };

        let probed = probe_accounts_concurrent(Some(&bin), &targets, true, true).await;
        let auth_pairs: Vec<(&str, &AccountAuthProbe)> = probed
            .iter()
            .filter_map(|r| r.auth.as_ref().map(|p| (r.account.id.as_str(), p)))
            .collect();
        if !auth_pairs.is_empty() {
            {
                let mut health = self.account_health.lock().await;
                for (id, probe) in &auth_pairs {
                    if probe.signed_in {
                        health.clear_if_auth_failure(id);
                    }
                }
            }
            self.sync_probes_metadata(auth_pairs).await;
        }

        let cfg_latest = self.snapshot_config().await;
        let mut results = Vec::with_capacity(probed.len());
        for res in &probed {
            results.push(build_account_usage_row(
                res,
                &cfg_latest.active_account,
                true,
            )?);
        }

        Ok(json!({
            "activeAccount": cfg_latest.active_account,
            "autoFailover": cfg_latest.auto_failover,
            "accounts": results,
        }))
    }
}

fn resolve_account(cfg: &PluginConfig, raw_id: Option<&str>) -> Result<AccountProfile> {
    match raw_id {
        Some(id) => {
            let norm = validate_account_id(id)?;
            cfg.find_account(&norm)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Unknown account '{norm}'"))
        }
        None => Ok(cfg.active_account_profile()),
    }
}
