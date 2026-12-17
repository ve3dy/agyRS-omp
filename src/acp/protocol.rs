use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthMethod {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: u32,
    #[serde(default)]
    pub agent_capabilities: Value,
    #[serde(default)]
    pub agent_info: Option<AgentInfo>,
    #[serde(default)]
    pub auth_methods: Vec<AuthMethod>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableModel {
    pub model_id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsInfo {
    #[serde(default)]
    pub available_models: Vec<AvailableModel>,
    #[serde(default)]
    pub current_model_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigSelectOption {
    pub value: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub current_value: Option<String>,
    #[serde(default)]
    pub options: Vec<ConfigSelectOption>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionNewResult {
    pub session_id: String,
    #[serde(default)]
    pub models: Option<ModelsInfo>,
    #[serde(default)]
    pub modes: Option<Value>,
    #[serde(default)]
    pub config_options: Vec<ConfigOption>,
    #[serde(rename = "_meta", default)]
    pub meta: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpHttpHeader {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpHttpServer {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<McpHttpHeader>,
}

impl McpHttpServer {
    pub fn new(name: impl Into<String>, url: impl Into<String>, bearer_token: &str) -> Self {
        Self {
            kind: "http".to_string(),
            name: name.into(),
            url: url.into(),
            headers: vec![McpHttpHeader {
                name: "Authorization".to_string(),
                value: format!("Bearer {bearer_token}"),
            }],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    #[serde(default)]
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpToolCallInfo {
    #[serde(default)]
    pub tool_call_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub raw_input: Value,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub raw_output: Option<Value>,
    #[serde(default)]
    pub content: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRequestParams {
    pub session_id: String,
    pub tool_call: AcpToolCallInfo,
    #[serde(default)]
    pub options: Vec<PermissionOption>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_read_tokens: u64,
    #[serde(default)]
    pub cached_write_tokens: u64,
    #[serde(default)]
    pub thought_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptResult {
    #[serde(default)]
    pub stop_reason: String,
    #[serde(default)]
    pub usage: Option<AcpUsage>,
    #[serde(rename = "_meta", default)]
    pub meta: Option<Value>,
}

/// Parsed ACP `session/update` payload variants we care about.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum SessionUpdateEvent {
    AgentMessageChunk {
        session_id: String,
        text: String,
    },
    AgentThoughtChunk {
        session_id: String,
        text: String,
    },
    ToolCall {
        session_id: String,
        info: AcpToolCallInfo,
    },
    ToolCallUpdate {
        session_id: String,
        info: AcpToolCallInfo,
    },
    UsageUpdate {
        session_id: String,
        used: u64,
        size: u64,
        turn_usage: Option<AcpUsage>,
    },
    ConfigOptionUpdate {
        session_id: String,
        config_options: Vec<ConfigOption>,
    },
    Other {
        session_id: String,
        kind: String,
        raw: Value,
    },
}

pub fn parse_session_update(params: &Value) -> Option<SessionUpdateEvent> {
    let session_id = params.get("sessionId")?.as_str()?.to_string();
    let update = params.get("update")?;
    let kind = update.get("sessionUpdate")?.as_str()?.to_string();

    match kind.as_str() {
        "agent_message_chunk" => {
            let text = extract_chunk_text(update).unwrap_or_default();
            Some(SessionUpdateEvent::AgentMessageChunk { session_id, text })
        }
        "agent_thought_chunk" => {
            let text = extract_chunk_text(update).unwrap_or_default();
            Some(SessionUpdateEvent::AgentThoughtChunk { session_id, text })
        }
        "tool_call" => {
            let info: AcpToolCallInfo = serde_json::from_value(update.clone()).ok()?;
            Some(SessionUpdateEvent::ToolCall { session_id, info })
        }
        "tool_call_update" => {
            let info: AcpToolCallInfo = serde_json::from_value(update.clone()).ok()?;
            Some(SessionUpdateEvent::ToolCallUpdate { session_id, info })
        }
        "usage_update" => {
            let used = update.get("used").and_then(|v| v.as_u64()).unwrap_or(0);
            let size = update.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            let turn_usage = update
                .pointer("/_meta/antigravity/turnUsage")
                .and_then(|v| serde_json::from_value::<AcpUsage>(v.clone()).ok());
            Some(SessionUpdateEvent::UsageUpdate {
                session_id,
                used,
                size,
                turn_usage,
            })
        }
        "config_option_update" => {
            let config_options = update
                .get("configOptions")
                .and_then(|v| serde_json::from_value::<Vec<ConfigOption>>(v.clone()).ok())
                .unwrap_or_default();
            Some(SessionUpdateEvent::ConfigOptionUpdate {
                session_id,
                config_options,
            })
        }
        _ => Some(SessionUpdateEvent::Other {
            session_id,
            kind,
            raw: update.clone(),
        }),
    }
}

fn extract_chunk_text(update: &Value) -> Option<String> {
    let content = update.get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    if let Some(t) = content.get("text").and_then(|v| v.as_str()) {
        return Some(t.to_string());
    }
    None
}
