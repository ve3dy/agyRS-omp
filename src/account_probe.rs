use crate::accounts::{
    AccountAuthProbe, AccountHealthSnapshot, AccountProfile, QuotaEntry, probe_account_status,
    probe_account_usage,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Semaphore;

const MAX_CONCURRENT_PROBES: usize = 4;

pub(crate) struct AccountProbeResult {
    pub(crate) account: AccountProfile,
    pub(crate) auth: Option<AccountAuthProbe>,
    pub(crate) usage: Option<Result<Vec<QuotaEntry>, String>>,
}

/// Pipelined, bounded-concurrency account probe shared by both `AccountPool::list_accounts` /
/// `AccountPool::probe_usage` and the standalone CLI (`agyrs-omp account list` / `usage`).
/// Preserves the input `accounts` slice ordering.
pub(crate) async fn probe_accounts_concurrent(
    agy_bin: Option<&Path>,
    accounts: &[AccountProfile],
    probe_auth: bool,
    probe_usage: bool,
) -> Vec<AccountProbeResult> {
    let Some(bin) = agy_bin else {
        return accounts
            .iter()
            .cloned()
            .map(|account| AccountProbeResult {
                account,
                auth: None,
                usage: None,
            })
            .collect();
    };
    if !probe_auth && !probe_usage {
        return accounts
            .iter()
            .cloned()
            .map(|account| AccountProbeResult {
                account,
                auth: None,
                usage: None,
            })
            .collect();
    }

    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_PROBES));
    let mut set = tokio::task::JoinSet::new();
    for (idx, acct) in accounts.iter().cloned().enumerate() {
        let bin = bin.to_path_buf();
        let sem = Arc::clone(&sem);
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.ok();
            let auth = if probe_auth {
                probe_account_status(&bin, &acct).await.ok()
            } else {
                None
            };
            let usage = if probe_usage {
                if auth.as_ref().is_some_and(|p| !p.signed_in) {
                    None
                } else {
                    Some(
                        probe_account_usage(&bin, &acct)
                            .await
                            .map_err(|e| format!("{e:#}")),
                    )
                }
            } else {
                None
            };
            (
                idx,
                AccountProbeResult {
                    account: acct,
                    auth,
                    usage,
                },
            )
        });
    }

    let mut ordered: Vec<(usize, AccountProbeResult)> = Vec::with_capacity(accounts.len());
    while let Some(joined) = set.join_next().await {
        if let Ok(item) = joined {
            ordered.push(item);
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    ordered.into_iter().map(|(_, res)| res).collect()
}

/// Shared JSON row builder for `list_accounts` (IPC & CLI).
pub(crate) fn build_account_list_row(
    acct: &AccountProfile,
    active_account: &str,
    auth: Option<&AccountAuthProbe>,
    usage: Option<&Result<Vec<QuotaEntry>, String>>,
    health: Option<&AccountHealthSnapshot>,
) -> Result<Value> {
    let mut row = json!({
        "id": acct.id,
        "active": acct.id == active_account,
        "isolatedHome": acct.isolated_home,
        "disabled": acct.disabled,
        "email": auth.and_then(|p| p.email.clone()).or_else(|| acct.email.clone()),
        "tierName": acct.tier_name,
        "signedIn": auth.map(|p| p.signed_in),
        "authMethod": auth.and_then(|p| p.method.clone()),
    });
    if let Some(h) = health {
        row["health"] = serde_json::to_value(h)?;
    }
    if let Some(usage_res) = usage {
        match usage_res {
            Ok(entries) => row["usage"] = serde_json::to_value(entries)?,
            Err(err) => row["usageError"] = json!(err),
        }
    }
    Ok(row)
}

/// Shared JSON row builder for `probe_usage` (IPC & CLI).
pub(crate) fn build_account_usage_row(
    res: &AccountProbeResult,
    active_account: &str,
    include_disabled: bool,
) -> Result<Value> {
    let mut row = json!({
        "id": res.account.id,
        "active": res.account.id == active_account,
        "email": res
            .auth
            .as_ref()
            .and_then(|s| s.email.clone())
            .or_else(|| res.account.email.clone()),
        "signedIn": res.auth.as_ref().map(|s| s.signed_in),
    });
    if include_disabled {
        row["disabled"] = json!(res.account.disabled);
    }
    match (&res.auth, &res.usage) {
        (Some(p), _) if !p.signed_in => row["error"] = json!("not signed in"),
        (_, Some(Ok(entries))) => row["usage"] = serde_json::to_value(entries)?,
        (_, Some(Err(err))) => row["error"] = json!(err),
        (_, None) => row["error"] = json!("usage probe unavailable"),
    }
    Ok(row)
}
