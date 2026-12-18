use crate::config::{CUSTOM_API_ID, PROVIDER_ID, PluginConfig};
use crate::nano_banana::{ImageGenRequest, run_nano_banana};
use crate::runtime::{ConfigPatch, OutboundEvent, Runtime, TurnRequest};
use crate::updater;
use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tracing::{debug, error};

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum IpcCommand {
    Init,
    Warmup {
        #[serde(default)]
        cwd: Option<String>,
    },
    RefreshModels {
        #[serde(default)]
        cwd: Option<String>,
    },
    StartTurn {
        params: TurnRequest,
    },
    CancelTurn {
        #[serde(rename = "turnId", default)]
        turn_id: String,
    },
    CloseSession {
        #[serde(rename = "sessionId", default)]
        session_id: String,
    },
    PermissionReply {
        #[serde(rename = "permissionId", default)]
        permission_id: String,
        #[serde(default)]
        allowed: bool,
    },
    GenerateImage {
        params: ImageGenRequest,
        #[serde(rename = "turnId", default)]
        turn_id: Option<String>,
    },
    SetConfig {
        #[serde(flatten)]
        patch: ConfigPatch,
    },
    Doctor {
        #[serde(default)]
        cwd: Option<String>,
    },
    CheckUpdate {
        #[serde(default)]
        force: bool,
    },
    Update {
        #[serde(default)]
        force: bool,
    },
    Login {
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        account: Option<String>,
    },
    Logout {
        #[serde(default)]
        account: Option<String>,
    },
    AccountList {
        #[serde(default = "default_true")]
        probe: bool,
        #[serde(default)]
        usage: bool,
    },
    AccountAdd {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        login: bool,
        #[serde(default)]
        method: Option<String>,
    },
    AccountUse {
        name: String,
    },
    AccountRemove {
        name: String,
    },
    AccountSetEnabled {
        name: String,
        enabled: bool,
    },
    AccountUsage {
        #[serde(default)]
        name: Option<String>,
    },
    AccountFailover {
        #[serde(default)]
        enabled: Option<bool>,
        #[serde(rename = "cooldownSecs", default)]
        cooldown_secs: Option<u64>,
    },
    Shutdown,
}

fn default_true() -> bool {
    true
}

pub async fn run_ipc_server(config: PluginConfig) -> Result<()> {
    let (wire_tx, mut wire_rx) = mpsc::unbounded_channel::<Value>();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<OutboundEvent>();

    let runtime = Runtime::new(config, event_tx).await?;

    // Forward typed Runtime OutboundEvents into the NDJSON stdout queue.
    let wire_tx_for_events = wire_tx.clone();
    let event_fwd_task = tokio::spawn(async move {
        while let Some(ev) = event_rx.recv().await {
            if let Ok(val) = serde_json::to_value(ev)
                && wire_tx_for_events.send(val).is_err() {
                    break;
                }
        }
    });

    // Dedicated stdout writer (NDJSON)
    let writer_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(msg) = wire_rx.recv().await {
            if let Ok(line) = serde_json::to_string(&msg) {
                if stdout.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if stdout.write_all(b"\n").await.is_err() {
                    break;
                }
                if stdout.flush().await.is_err() {
                    break;
                }
            }
        }
    });

    let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = stdin_lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let raw: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                error!("invalid IPC JSON from host: {err}");
                continue;
            }
        };

        let req_id = raw.get("reqId").cloned();
        let parsed: IpcCommand = match serde_json::from_value(raw) {
            Ok(cmd) => cmd,
            Err(err) => {
                if let Some(id) = req_id {
                    let _ = wire_tx.send(json!({
                        "reqId": id,
                        "ok": false,
                        "error": format!("Invalid IPC command: {err}")
                    }));
                } else {
                    debug!("ignored invalid fire-and-forget IPC command: {err}");
                }
                continue;
            }
        };

        match parsed {
            IpcCommand::Shutdown => {
                runtime.shutdown().await;
                if let Some(id) = req_id {
                    let _ = wire_tx.send(json!({ "reqId": id, "ok": true, "result": {} }));
                }
                break;
            }
            // Register turn synchronously BEFORE spawning so an immediate `cancel_turn` can never race!
            IpcCommand::StartTurn { params } => {
                let turn_id = params.turn_id.clone();
                let cancel_rx = runtime.register_turn(&turn_id).await;
                let rt = Arc::clone(&runtime);
                tokio::spawn(async move {
                    rt.run_turn(params, cancel_rx).await;
                });
                if let Some(id) = req_id {
                    let _ = wire_tx.send(json!({
                        "reqId": id,
                        "ok": true,
                        "result": { "turnId": turn_id, "started": true }
                    }));
                }
            }
            // Cancel synchronously on the reader loop for instant response
            IpcCommand::CancelTurn { turn_id } => {
                if !turn_id.is_empty() {
                    runtime.cancel_turn(&turn_id).await;
                }
                if let Some(id) = req_id {
                    let _ = wire_tx.send(json!({
                        "reqId": id,
                        "ok": true,
                        "result": { "cancelled": true }
                    }));
                }
            }
            // Register turn synchronously BEFORE spawning so an immediate `cancel_turn` can never race,
            // and always unregister on completion so `active_turns` never leaks.
            IpcCommand::GenerateImage { params, turn_id } => {
                let clean_turn_id = turn_id.filter(|tid| !tid.is_empty());
                let cancel_rx = match clean_turn_id.as_deref() {
                    Some(tid) => Some(runtime.register_turn(tid).await),
                    None => None,
                };
                let rt = Arc::clone(&runtime);
                let tx = wire_tx.clone();
                tokio::spawn(async move {
                    let cfg = rt.config_snapshot().await;
                    let outcome = match run_nano_banana(&cfg, &params, cancel_rx).await {
                        Ok(res) => serde_json::to_value(res).map_err(anyhow::Error::from),
                        Err(err) => Err(err),
                    };
                    if let Some(tid) = clean_turn_id.as_deref() {
                        rt.unregister_turn(tid).await;
                    }
                    if let Some(id) = req_id {
                        let reply = match outcome {
                            Ok(result) => json!({ "reqId": id, "ok": true, "result": result }),
                            Err(err) => {
                                json!({ "reqId": id, "ok": false, "error": format!("{err:#}") })
                            }
                        };
                        let _ = tx.send(reply);
                    } else if let Err(err) = outcome {
                        debug!("fire-and-forget generate_image IPC cmd error: {err:#}");
                    }
                });
            }
            other => {
                let rt = Arc::clone(&runtime);
                let tx = wire_tx.clone();
                tokio::spawn(async move {
                    let outcome = dispatch_command(rt, other).await;
                    if let Some(id) = req_id {
                        let reply = match outcome {
                            Ok(result) => json!({ "reqId": id, "ok": true, "result": result }),
                            Err(err) => {
                                json!({ "reqId": id, "ok": false, "error": format!("{err:#}") })
                            }
                        };
                        let _ = tx.send(reply);
                    } else if let Err(err) = outcome {
                        debug!("fire-and-forget IPC cmd error: {err:#}");
                    }
                });
            }
        }
    }

    runtime.shutdown().await;
    drop(runtime);
    drop(wire_tx);
    let _ = event_fwd_task.await;
    let _ = writer_task.await;
    Ok(())
}

async fn dispatch_command(runtime: Arc<Runtime>, cmd: IpcCommand) -> Result<Value> {
    match cmd {
        IpcCommand::Init => {
            let models = runtime.get_omp_models().await;
            let cfg = runtime.config_snapshot().await;
            let agy_bin = cfg.resolve_agy_bin().ok().map(|p| p.display().to_string());
            Ok(json!({
                "providerId": PROVIDER_ID,
                "apiId": CUSTOM_API_ID,
                "version": env!("CARGO_PKG_VERSION"),
                "agyBin": agy_bin,
                "config": cfg,
                "models": models
            }))
        }
        IpcCommand::Warmup { cwd } => {
            let cwd = cwd
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            runtime.warmup(&cwd).await?;
            let models = runtime.get_omp_models().await;
            let cfg = runtime.config_snapshot().await;
            let update_check = if cfg.auto_update_check {
                updater::check_for_update(false).await.ok()
            } else {
                None
            };
            Ok(json!({
                "warm": true,
                "models": models,
                "update": update_check
            }))
        }
        IpcCommand::RefreshModels { cwd } => {
            let cwd = cwd
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let cache = runtime.refresh_models(&cwd).await?;
            let models = runtime.get_omp_models().await;
            Ok(json!({
                "agyVersion": cache.agy_version,
                "tierName": cache.tier_name,
                "count": models.len(),
                "models": models
            }))
        }
        IpcCommand::CloseSession { session_id } => {
            if !session_id.is_empty() {
                runtime.close_session(&session_id).await;
            }
            Ok(json!({ "closed": true }))
        }
        IpcCommand::PermissionReply {
            permission_id,
            allowed,
        } => {
            runtime.reply_permission(&permission_id, allowed).await;
            Ok(json!({ "ok": true }))
        }
        IpcCommand::SetConfig { patch } => {
            let updated = runtime.update_config(patch).await?;
            Ok(serde_json::to_value(updated)?)
        }
        IpcCommand::Doctor { cwd } => {
            let cwd = cwd
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let mut report = runtime.doctor_report(&cwd).await?;
            let cfg = runtime.config_snapshot().await;
            if cfg.auto_update_check
                && let Ok(check) = updater::check_for_update(false).await
            {
                report["update"] = serde_json::to_value(check)?;
            }
            Ok(report)
        }
        IpcCommand::CheckUpdate { force } => {
            let res = updater::check_for_update(force).await?;
            Ok(serde_json::to_value(res)?)
        }
        IpcCommand::Update { force } => {
            let res = updater::perform_update(force).await?;
            Ok(serde_json::to_value(res)?)
        }
        IpcCommand::Login { method, account } => {
            let method = method.unwrap_or_else(|| "oauth-personal".to_string());
            runtime.login_account(account.as_deref(), &method).await
        }
        IpcCommand::Logout { account } => runtime.logout_account(account.as_deref()).await,
        IpcCommand::AccountList { probe, usage } => runtime.list_accounts(probe, usage).await,
        IpcCommand::AccountAdd {
            name,
            login,
            method,
        } => {
            let login_method = if login {
                Some(method.as_deref().unwrap_or("oauth-personal"))
            } else {
                None
            };
            let clean_name = name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            runtime.add_account(clean_name, login_method).await
        }
        IpcCommand::AccountUse { name } => runtime.switch_account(&name).await,
        IpcCommand::AccountRemove { name } => runtime.remove_account(&name).await,
        IpcCommand::AccountSetEnabled { name, enabled } => {
            runtime.set_account_enabled(&name, enabled).await
        }
        IpcCommand::AccountUsage { name } => runtime.probe_usage(name.as_deref()).await,
        IpcCommand::AccountFailover {
            enabled,
            cooldown_secs,
        } => runtime.set_failover_config(enabled, cooldown_secs).await,
        IpcCommand::StartTurn { .. }
        | IpcCommand::CancelTurn { .. }
        | IpcCommand::GenerateImage { .. }
        | IpcCommand::Shutdown => {
            unreachable!("handled inline on IPC reader loop")
        }
    }
}
