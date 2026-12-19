use crate::acp::protocol::{
    ConfigOption, InitializeResult, JsonRpcError, McpHttpServer, PermissionOutcome,
    PermissionRequestParams, PromptResult, SessionNewResult, SessionUpdateEvent,
    parse_session_update,
};
use crate::account_fs::ensure_isolated_gemini_dir_for_account;
use crate::acp::rpc::{IncomingNotification, IncomingRequestHandler, RpcConnection};
use crate::accounts::{AccountProfile, env_overrides_for_account};
use crate::config::{
    GuardProfile, PluginConfig, resolve_safe_app_data_dir, validate_app_data_dir_name,
};
use crate::models::{ModelsCache, build_models_cache};
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::warn;

const CONTROL_RPC_TIMEOUT: Duration = Duration::from_secs(60);

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Typed permission callback invoked when the ACP server sends `session/request_permission`.
/// JSON-RPC framing and error codes stay hidden inside `StdioAcpBackend`.
pub type PermissionHandler = Arc<
    dyn Fn(PermissionRequestParams) -> Pin<Box<dyn Future<Output = PermissionOutcome> + Send>>
        + Send
        + Sync,
>;

/// Session-scoped stream of decoded `SessionUpdateEvent`s plus the final `PromptResult`.
/// Dropping `PromptStream` aborts its background worker task so detached tasks never leak.
pub struct PromptStream {
    pub updates_rx: mpsc::UnboundedReceiver<SessionUpdateEvent>,
    pub done_rx: oneshot::Receiver<Result<PromptResult, String>>,
    worker: Option<JoinHandle<()>>,
}

impl PromptStream {
    pub fn from_channels(
        updates_rx: mpsc::UnboundedReceiver<SessionUpdateEvent>,
        done_rx: oneshot::Receiver<Result<PromptResult, String>>,
        worker: Option<JoinHandle<()>>,
    ) -> Self {
        Self {
            updates_rx,
            done_rx,
            worker,
        }
    }
}

impl Drop for PromptStream {
    fn drop(&mut self) {
        if let Some(handle) = self.worker.take() {
            handle.abort();
        }
    }
}

/// Deep seam hiding ACP stdio transport, JSON-RPC framing, broadcast demuxing, and permission
/// decoding. Backed by `StdioAcpBackend` in production and scripted fake backends in tests.
pub trait AcpBackend: Send + Sync {
    fn init_info(&self) -> &InitializeResult;

    fn is_alive(&self) -> BoxFuture<'_, bool>;

    fn shutdown(&self) -> BoxFuture<'_, ()>;

    fn session_new<'a>(
        &'a self,
        cwd: &'a Path,
        mcp_servers: Vec<McpHttpServer>,
        system_prompt_append: Option<&'a str>,
    ) -> BoxFuture<'a, Result<SessionNewResult>>;

    fn session_set_config_option<'a>(
        &'a self,
        session_id: &'a str,
        config_id: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ConfigOption>>>;

    fn start_prompt(&self, session_id: String, prompt_blocks: Vec<Value>) -> PromptStream;

    fn session_cancel(&self, session_id: &str) -> Result<()>;

    fn session_close<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Result<()>>;

    fn authenticate<'a>(&'a self, method_id: &'a str) -> BoxFuture<'a, Result<Value>>;

    fn logout(&self) -> BoxFuture<'_, Result<Value>>;
}

pub async fn discover_models(backend: &dyn AcpBackend, cwd: &Path) -> Result<ModelsCache> {
    let session = backend.session_new(cwd, vec![], None).await?;
    let cache = build_models_cache(
        &session,
        backend.init_info().agent_info.as_ref().map(|i| i.version.clone()),
    );
    let _ = backend.session_close(&session.session_id).await;
    Ok(cache)
}

fn forward_matching_update(
    notif: IncomingNotification,
    fwd_sid: &str,
    fwd_tx: &mpsc::UnboundedSender<SessionUpdateEvent>,
) {
    if notif.method == "session/update"
        && notif.params.get("sessionId").and_then(Value::as_str) == Some(fwd_sid)
        && let Some(ev) = parse_session_update(&notif.params)
        && ev.session_id() == fwd_sid
    {
        let _ = fwd_tx.send(ev);
    }
}

fn resolve_acp_app_data_dir(config: &PluginConfig) -> Result<Option<String>> {
    if config.isolate_gemini_dir {
        Ok(Some(resolve_safe_app_data_dir(
            config.app_data_dir.as_deref(),
        )?))
    } else if let Some(app_dir) = &config.app_data_dir
        && !app_dir.trim().is_empty()
    {
        Ok(Some(validate_app_data_dir_name(app_dir)?))
    } else {
        Ok(None)
    }
}

pub struct StdioAcpBackend {
    rpc: Arc<RpcConnection>,
    init: InitializeResult,
}

impl StdioAcpBackend {
    pub async fn connect(
        config: &PluginConfig,
        profile: GuardProfile,
        permission_handler: Option<PermissionHandler>,
    ) -> Result<Arc<Self>> {
        let account = config.active_account_profile();
        Self::connect_for_account(config, &account, profile, permission_handler).await
    }

    pub async fn connect_for_account(
        config: &PluginConfig,
        account: &AccountProfile,
        profile: GuardProfile,
        permission_handler: Option<PermissionHandler>,
    ) -> Result<Arc<Self>> {
        let bin = config.resolve_agy_bin()?;
        let mut args = vec!["acp".to_string(), "--stdio".to_string()];

        let resolved_app_dir = resolve_acp_app_data_dir(config)?;
        if let Some(safe_app_dir) = &resolved_app_dir {
            args.push(format!("--app_data_dir={safe_app_dir}"));
        }
        if config.isolate_gemini_dir {
            let gemini_dir = ensure_isolated_gemini_dir_for_account(
                profile,
                account,
                resolved_app_dir.as_deref(),
            )?;
            args.push(format!("--gemini-dir={}", gemini_dir.display()));
        }
        if !config.include_default_customizations {
            args.push("--include-default-customizations=false".to_string());
        }
        if config.should_skip_agy_permissions(profile) {
            args.push("--dangerously-skip-permissions".to_string());
        }
        if config.sandbox {
            args.push("--sandbox".to_string());
        }
        if config.disable_telemetry {
            args.push("--disable-telemetry".to_string());
        }
        for extra in &config.extra_args {
            args.push(extra.clone());
        }

        let env_overrides = env_overrides_for_account(account)?;
        let rpc = RpcConnection::spawn(&bin, &args, &env_overrides)?;
        if let Some(perm_cb) = permission_handler {
            let rpc_handler: IncomingRequestHandler = Arc::new(move |method, params| {
                let perm_cb = Arc::clone(&perm_cb);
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
                    let outcome = perm_cb(parsed).await;
                    Ok(outcome.to_json())
                })
            });
            rpc.set_request_handler(rpc_handler).await;
        }

        let init_val = rpc
            .request_with_timeout(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "fs": {
                            "readTextFile": false,
                            "writeTextFile": false
                        },
                        "terminal": false
                    },
                    "clientInfo": {
                        "name": "agyrs-omp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
                Some(CONTROL_RPC_TIMEOUT),
            )
            .await
            .context("ACP initialize failed")?;

        let init: InitializeResult =
            serde_json::from_value(init_val).context("failed to parse ACP InitializeResult")?;

        Ok(Arc::new(Self { rpc, init }))
    }
}

impl AcpBackend for StdioAcpBackend {
    fn init_info(&self) -> &InitializeResult {
        &self.init
    }

    fn is_alive(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.rpc.is_alive().await })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move { self.rpc.shutdown().await })
    }

    fn session_new<'a>(
        &'a self,
        cwd: &'a Path,
        mcp_servers: Vec<McpHttpServer>,
        system_prompt_append: Option<&'a str>,
    ) -> BoxFuture<'a, Result<SessionNewResult>> {
        Box::pin(async move {
            let mut params = json!({
                "cwd": cwd.display().to_string(),
                "mcpServers": mcp_servers,
            });
            if let Some(append) = system_prompt_append
                && !append.trim().is_empty() {
                    params["_meta"] = json!({
                        "antigravity": {
                            "systemPrompt": {
                                "append": append
                            }
                        }
                    });
                }
            let val = self
                .rpc
                .request_with_timeout("session/new", params, Some(CONTROL_RPC_TIMEOUT))
                .await?;
            let res: SessionNewResult =
                serde_json::from_value(val).context("failed to parse session/new result")?;
            Ok(res)
        })
    }

    fn session_set_config_option<'a>(
        &'a self,
        session_id: &'a str,
        config_id: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ConfigOption>>> {
        Box::pin(async move {
            let val = self
                .rpc
                .request_with_timeout(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": config_id,
                        "value": value
                    }),
                    Some(CONTROL_RPC_TIMEOUT),
                )
                .await?;
            let opts = match val.get("configOptions") {
                Some(v) => match Vec::<ConfigOption>::deserialize(v) {
                    Ok(opts) => opts,
                    Err(err) => {
                        warn!(
                            session_id = %session_id,
                            config_id = %config_id,
                            "failed to deserialize configOptions in session/set_config_option response: {err}"
                        );
                        Vec::new()
                    }
                },
                None => Vec::new(),
            };
            Ok(opts)
        })
    }

    fn start_prompt(&self, session_id: String, prompt_blocks: Vec<Value>) -> PromptStream {
        // Subscribe BEFORE firing `session/prompt` so zero session/update notifications are missed.
        let mut broadcast_rx = self.rpc.subscribe_notifications();
        let (updates_tx, updates_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = oneshot::channel();
        let rpc = Arc::clone(&self.rpc);

        let worker = tokio::spawn(async move {
            let (stop_fwd_tx, mut stop_fwd_rx) = oneshot::channel::<()>();
            let fwd_sid = session_id.clone();
            let fwd_tx = updates_tx;

            let fwd_task = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        stop_rx_res = &mut stop_fwd_rx => {
                            if stop_rx_res.is_ok() {
                                while let Ok(notif) = broadcast_rx.try_recv() {
                                    forward_matching_update(notif, &fwd_sid, &fwd_tx);
                                }
                            }
                            break;
                        }
                        recv = broadcast_rx.recv() => {
                            match recv {
                                Ok(notif) => {
                                    forward_matching_update(notif, &fwd_sid, &fwd_tx);
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                    warn!(session_id = %fwd_sid, skipped, "ACP notification broadcast lagged");
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }
                }
            });

            let prompt_res = rpc
                .request(
                    "session/prompt",
                    json!({
                        "sessionId": session_id,
                        "prompt": prompt_blocks
                    }),
                )
                .await
                .and_then(|val| {
                    serde_json::from_value::<PromptResult>(val)
                        .context("failed to parse session/prompt result")
                })
                .map_err(|e| format!("{e:#}"));

            let _ = stop_fwd_tx.send(());
            let _ = fwd_task.await;
            let _ = done_tx.send(prompt_res);
        });

        PromptStream::from_channels(updates_rx, done_rx, Some(worker))
    }

    fn session_cancel(&self, session_id: &str) -> Result<()> {
        self.rpc
            .notify("session/cancel", json!({ "sessionId": session_id }))
    }

    fn session_close<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let _ = self
                .rpc
                .request_with_timeout(
                    "session/close",
                    json!({ "sessionId": session_id }),
                    Some(Duration::from_secs(10)),
                )
                .await?;
            Ok(())
        })
    }

    fn authenticate<'a>(&'a self, method_id: &'a str) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            self.rpc
                .request("authenticate", json!({ "methodId": method_id }))
                .await
        })
    }

    fn logout(&self) -> BoxFuture<'_, Result<Value>> {
        Box::pin(async move {
            match self
                .rpc
                .request_with_timeout("logout", json!({}), Some(CONTROL_RPC_TIMEOUT))
                .await
            {
                Ok(v) => Ok(v),
                Err(err) => {
                    let msg = format!("{err:#}");
                    if msg.contains("-32601") || msg.contains("Method not found") {
                        self.rpc
                            .request_with_timeout(
                                "auth/logout",
                                json!({}),
                                Some(CONTROL_RPC_TIMEOUT),
                            )
                            .await
                    } else {
                        Err(err)
                    }
                }
            }
        })
    }
}

/// Wait until a cancellation watch channel becomes `true` (never resolves if the sender is dropped
/// without signalling `true`).
pub(crate) async fn wait_for_cancel(rx: &mut tokio::sync::watch::Receiver<bool>) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_APP_DATA_DIR;

    #[test]
    fn resolve_acp_app_data_dir_stays_consistent_when_isolated() {
        let mut cfg = PluginConfig {
            isolate_gemini_dir: true,
            app_data_dir: None,
            ..Default::default()
        };
        assert_eq!(
            resolve_acp_app_data_dir(&cfg).unwrap().as_deref(),
            Some(DEFAULT_APP_DATA_DIR)
        );

        cfg.app_data_dir = Some("   ".to_string());
        assert_eq!(
            resolve_acp_app_data_dir(&cfg).unwrap().as_deref(),
            Some(DEFAULT_APP_DATA_DIR)
        );

        cfg.app_data_dir = Some("custom-dir".to_string());
        assert_eq!(
            resolve_acp_app_data_dir(&cfg).unwrap().as_deref(),
            Some("custom-dir")
        );

        cfg.isolate_gemini_dir = false;
        cfg.app_data_dir = None;
        assert_eq!(resolve_acp_app_data_dir(&cfg).unwrap(), None);
    }
}
