use crate::config::{CUSTOM_API_ID, PROVIDER_ID, PermissionMode, PluginConfig, ToolMode};
use crate::nano_banana::{ImageGenRequest, run_nano_banana};
use crate::runtime::{Runtime, TurnRequest};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tracing::{debug, error};

pub async fn run_ipc_server(config: PluginConfig) -> Result<()> {
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<Value>();
    let runtime = Runtime::new(config, outbound_tx.clone()).await?;

    // Dedicated stdout writer (NDJSON)
    let writer_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(msg) = outbound_rx.recv().await {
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
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                error!("invalid IPC JSON from host: {err}");
                continue;
            }
        };

        let cmd = msg
            .get("cmd")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let req_id = msg.get("reqId").cloned();

        if cmd == "shutdown" {
            runtime.shutdown().await;
            if let Some(id) = req_id {
                let _ = outbound_tx.send(json!({ "reqId": id, "ok": true, "result": {} }));
            }
            break;
        }

        let rt = Arc::clone(&runtime);
        let tx = outbound_tx.clone();
        tokio::spawn(async move {
            let outcome = dispatch_command(rt, &cmd, msg).await;
            if let Some(id) = req_id {
                let reply = match outcome {
                    Ok(result) => json!({ "reqId": id, "ok": true, "result": result }),
                    Err(err) => json!({ "reqId": id, "ok": false, "error": format!("{err:#}") }),
                };
                let _ = tx.send(reply);
            } else if let Err(err) = outcome {
                debug!("fire-and-forget IPC cmd {cmd} error: {err:#}");
            }
        });
    }

    runtime.shutdown().await;
    drop(outbound_tx);
    let _ = writer_task.await;
    Ok(())
}

async fn dispatch_command(runtime: Arc<Runtime>, cmd: &str, msg: Value) -> Result<Value> {
    match cmd {
        "init" => {
            let models = runtime.get_omp_models().await;
            let cfg = runtime.config.read().await.clone();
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
        "refresh_models" => {
            let cwd = msg
                .get("cwd")
                .and_then(|v| v.as_str())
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
        "start_turn" => {
            let payload = msg.get("params").cloned().unwrap_or(msg);
            let req: TurnRequest = serde_json::from_value(payload)?;
            let turn_id = req.turn_id.clone();
            tokio::spawn(async move {
                runtime.run_turn(req).await;
            });
            Ok(json!({ "turnId": turn_id, "started": true }))
        }
        "cancel_turn" => {
            if let Some(turn_id) = msg.get("turnId").and_then(|v| v.as_str()) {
                runtime.cancel_turn(turn_id).await;
            }
            Ok(json!({ "cancelled": true }))
        }
        "close_session" => {
            if let Some(sid) = msg.get("sessionId").and_then(|v| v.as_str()) {
                runtime.close_session(sid).await;
            }
            Ok(json!({ "closed": true }))
        }
        "permission_reply" => {
            let pid = msg
                .get("permissionId")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let allowed = msg.get("allowed").and_then(|v| v.as_bool()).unwrap_or(false);
            runtime.reply_permission(pid, allowed).await;
            Ok(json!({ "ok": true }))
        }
        "generate_image" => {
            let payload = msg.get("params").cloned().unwrap_or(msg);
            let req: ImageGenRequest = serde_json::from_value(payload)?;
            let cfg = runtime.config.read().await.clone();
            let res = run_nano_banana(&cfg, &req).await?;
            Ok(serde_json::to_value(res)?)
        }
        "set_config" => {
            let mut cfg = runtime.config.write().await;
            if let Some(tm) = msg.get("toolMode").and_then(|v| v.as_str()) {
                match tm {
                    "bridged" => cfg.tool_mode = ToolMode::Bridged,
                    "native-acp" | "native" => cfg.tool_mode = ToolMode::NativeAcp,
                    other => anyhow::bail!("Invalid toolMode '{other}'; expected 'bridged' or 'native-acp'"),
                }
            }
            if let Some(pm) = msg.get("permissionMode").and_then(|v| v.as_str()) {
                match pm {
                    "default" => cfg.permission_mode = PermissionMode::Default,
                    "auto-edit" => cfg.permission_mode = PermissionMode::AutoEdit,
                    "yolo" => cfg.permission_mode = PermissionMode::Yolo,
                    other => anyhow::bail!("Invalid permissionMode '{other}'; expected 'default', 'auto-edit', or 'yolo'"),
                }
            }
            if let Some(im) = msg.get("imageModel").and_then(|v| v.as_str()) {
                if !im.trim().is_empty() {
                    cfg.image_model = im.trim().to_string();
                }
            }
            cfg.save()?;
            Ok(serde_json::to_value(&*cfg)?)
        }
        "doctor" => {
            let cwd = msg
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let cfg = runtime.config.read().await.clone();
            let bin = cfg.resolve_agy_bin()?;
            let client = runtime.ensure_acp().await?;
            let cache = runtime.refresh_models(&cwd).await?;
            let active_sessions = runtime.active_session_count().await;
            Ok(json!({
                "agyBin": bin.display().to_string(),
                "agentInfo": client.init.agent_info,
                "protocolVersion": client.init.protocol_version,
                "authMethods": client.init.auth_methods,
                "tierName": cache.tier_name,
                "modelCount": cache.models.len(),
                "models": cache.models.iter().map(|m| &m.id).collect::<Vec<_>>(),
                "toolMode": cfg.tool_mode,
                "permissionMode": cfg.permission_mode,
                "activeSessions": active_sessions,
                "nanoBanana": {
                    "available": true,
                    "via": "invoke_subagent(image-generator)",
                    "dispatcherModel": cfg.image_model
                }
            }))
        }
        "login" => {
            let method = msg
                .get("method")
                .and_then(|v| v.as_str())
                .unwrap_or("oauth-personal");
            let client = runtime.ensure_acp().await?;
            let res = client.authenticate(method).await?;
            Ok(json!({ "method": method, "result": res }))
        }
        "logout" => {
            let client = runtime.ensure_acp().await?;
            let res = client.logout().await?;
            Ok(json!({ "result": res }))
        }
        other => anyhow::bail!("Unknown IPC command: {other}"),
    }
}
