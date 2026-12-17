use crate::acp::protocol::{
    ConfigOption, InitializeResult, McpHttpServer, PromptResult, SessionNewResult,
    SessionUpdateEvent, parse_session_update,
};
use crate::acp::rpc::{IncomingRequestHandler, RpcConnection};
use crate::config::{
    DiscoveredModel, ModelsCache, PluginConfig, infer_context_and_max_tokens, now_ms,
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::broadcast;

pub struct AcpClient {
    rpc: Arc<RpcConnection>,
    pub init: InitializeResult,
    #[allow(dead_code)]
    pub agy_bin: String,
}

impl AcpClient {
    pub async fn connect(config: &PluginConfig, handler: Option<IncomingRequestHandler>) -> Result<Arc<Self>> {
        let bin = config.resolve_agy_bin()?;
        let mut args = vec!["acp".to_string(), "--stdio".to_string()];
        if let Some(ref app_dir) = config.app_data_dir {
            if !app_dir.trim().is_empty() {
                args.push(format!("--app_data_dir={app_dir}"));
            }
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

        let rpc = RpcConnection::spawn(&bin, &args, &[])?;
        if let Some(h) = handler {
            rpc.set_request_handler(h).await;
        }

        let init_val = rpc
            .request(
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
            )
            .await
            .context("ACP initialize failed")?;

        let init: InitializeResult =
            serde_json::from_value(init_val).context("failed to parse ACP InitializeResult")?;

        Ok(Arc::new(Self {
            rpc,
            init,
            agy_bin: bin.display().to_string(),
        }))
    }

    pub fn subscribe_updates(&self) -> broadcast::Receiver<crate::acp::rpc::IncomingNotification> {
        self.rpc.subscribe_notifications()
    }

    pub async fn is_alive(&self) -> bool {
        self.rpc.is_alive().await
    }

    pub async fn shutdown(&self) {
        self.rpc.shutdown().await;
    }

    pub async fn session_new(
        &self,
        cwd: &Path,
        mcp_servers: Vec<McpHttpServer>,
        system_prompt_append: Option<&str>,
    ) -> Result<SessionNewResult> {
        let mut params = json!({
            "cwd": cwd.display().to_string(),
            "mcpServers": mcp_servers,
        });
        if let Some(append) = system_prompt_append {
            if !append.trim().is_empty() {
                params["_meta"] = json!({
                    "antigravity": {
                        "systemPrompt": {
                            "append": append
                        }
                    }
                });
            }
        }
        let val = self.rpc.request("session/new", params).await?;
        let res: SessionNewResult =
            serde_json::from_value(val).context("failed to parse session/new result")?;
        Ok(res)
    }

    pub async fn session_set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<Vec<ConfigOption>> {
        let val = self
            .rpc
            .request(
                "session/set_config_option",
                json!({
                    "sessionId": session_id,
                    "configId": config_id,
                    "value": value
                }),
            )
            .await?;
        let opts = val
            .get("configOptions")
            .and_then(|v| serde_json::from_value::<Vec<ConfigOption>>(v.clone()).ok())
            .unwrap_or_default();
        Ok(opts)
    }

    pub async fn session_prompt(
        &self,
        session_id: &str,
        prompt_blocks: Vec<Value>,
    ) -> Result<PromptResult> {
        let val = self
            .rpc
            .request(
                "session/prompt",
                json!({
                    "sessionId": session_id,
                    "prompt": prompt_blocks
                }),
            )
            .await?;
        let res: PromptResult =
            serde_json::from_value(val).context("failed to parse session/prompt result")?;
        Ok(res)
    }

    pub fn session_cancel(&self, session_id: &str) -> Result<()> {
        self.rpc
            .notify("session/cancel", json!({ "sessionId": session_id }))
    }

    pub async fn session_close(&self, session_id: &str) -> Result<()> {
        let _ = self
            .rpc
            .request("session/close", json!({ "sessionId": session_id }))
            .await?;
        Ok(())
    }

    pub async fn authenticate(&self, method_id: &str) -> Result<Value> {
        self.rpc
            .request("authenticate", json!({ "methodId": method_id }))
            .await
    }

    pub async fn logout(&self) -> Result<Value> {
        self.rpc.request("auth/logout", json!({})).await
    }

    /// Discover available models and per-model valid effort levels from a live `session/new` probe.
    pub async fn discover_models(&self, cwd: &Path) -> Result<ModelsCache> {
        let session = self.session_new(cwd, vec![], None).await?;
        let cache = build_models_cache(
            &session,
            self.init.agent_info.as_ref().map(|i| i.version.clone()),
        );
        let _ = self.session_close(&session.session_id).await;
        Ok(cache)
    }
}

pub fn build_models_cache(session: &SessionNewResult, agy_version: Option<String>) -> ModelsCache {
    let effort_order = ["minimal", "low", "medium", "high", "xhigh", "max"];

    // Map base model ID -> set of supported efforts derived from `models.availableModels`
    let mut efforts_by_base: HashMap<String, Vec<String>> = HashMap::new();
    let mut default_effort_by_base: HashMap<String, String> = HashMap::new();

    if let Some(ref models_info) = session.models {
        for m in &models_info.available_models {
            for eff in effort_order {
                let suffix = format!("-{eff}");
                if let Some(base) = m.model_id.strip_suffix(&suffix) {
                    let entry = efforts_by_base.entry(base.to_string()).or_default();
                    if !entry.iter().any(|e| e == eff) {
                        entry.push(eff.to_string());
                    }
                    default_effort_by_base
                        .entry(base.to_string())
                        .or_insert_with(|| eff.to_string());
                    break;
                }
            }
        }
    }

    // Sort efforts in canonical ascending order
    for list in efforts_by_base.values_mut() {
        list.sort_by_key(|e| {
            effort_order
                .iter()
                .position(|k| k == e)
                .unwrap_or(usize::MAX)
        });
    }

    let mut discovered = Vec::new();

    if let Some(model_cfg) = session.config_options.iter().find(|c| c.id == "model") {
        for opt in &model_cfg.options {
            let (ctx_win, max_tok) = infer_context_and_max_tokens(&opt.value);
            let efforts = efforts_by_base.remove(&opt.value).unwrap_or_default();
            let default_effort = default_effort_by_base.remove(&opt.value).or_else(|| {
                if efforts.iter().any(|e| e == "high") {
                    Some("high".to_string())
                } else {
                    efforts.last().cloned()
                }
            });
            discovered.push(DiscoveredModel {
                id: opt.value.clone(),
                name: opt.name.clone(),
                efforts,
                default_effort,
                context_window: ctx_win,
                max_tokens: max_tok,
                reasoning: true,
                supports_images: true,
            });
        }
    } else if let Some(ref models_info) = session.models {
        // Fallback if configOptions is absent: expose availableModels directly
        for m in &models_info.available_models {
            let (ctx_win, max_tok) = infer_context_and_max_tokens(&m.model_id);
            discovered.push(DiscoveredModel {
                id: m.model_id.clone(),
                name: m.name.clone(),
                efforts: vec![],
                default_effort: None,
                context_window: ctx_win,
                max_tokens: max_tok,
                reasoning: true,
                supports_images: true,
            });
        }
    }

    let tier_name = session
        .meta
        .as_ref()
        .and_then(|m| m.pointer("/antigravity/tier/name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    ModelsCache {
        schema_version: 1,
        discovered_at_ms: now_ms(),
        agy_version,
        tier_name,
        models: discovered,
    }
}

pub fn decode_update(notif: &crate::acp::rpc::IncomingNotification) -> Option<SessionUpdateEvent> {
    if notif.method != "session/update" {
        return None;
    }
    parse_session_update(&notif.params)
}
