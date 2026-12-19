use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::warn;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionOutcome {
    Selected(String),
    Cancelled,
}

impl PermissionOutcome {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Selected(option_id) => json!({
                "outcome": {
                    "outcome": "selected",
                    "optionId": option_id
                }
            }),
            Self::Cancelled => json!({
                "outcome": {
                    "outcome": "cancelled"
                }
            }),
        }
    }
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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

impl AcpUsage {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cached_read_tokens == 0
            && self.cached_write_tokens == 0
            && self.thought_tokens == 0
            && self.total_tokens == 0
    }

    /// Compute the monotonic delta (`self - prev`) for cumulative ACP `turnUsage` counters.
    /// Verified empirically against `agy acp`: `output_tokens` already includes `thought_tokens`,
    /// and `total_tokens = input_tokens + cached_read_tokens + cached_write_tokens + output_tokens`.
    pub fn saturating_sub(&self, prev: &AcpUsage) -> AcpUsage {
        let input_tokens = self.input_tokens.saturating_sub(prev.input_tokens);
        let output_tokens = self.output_tokens.saturating_sub(prev.output_tokens);
        let cached_read_tokens = self.cached_read_tokens.saturating_sub(prev.cached_read_tokens);
        let cached_write_tokens = self
            .cached_write_tokens
            .saturating_sub(prev.cached_write_tokens);
        let thought_tokens = self.thought_tokens.saturating_sub(prev.thought_tokens);
        let computed_total = input_tokens
            .saturating_add(output_tokens)
            .saturating_add(cached_read_tokens)
            .saturating_add(cached_write_tokens);
        let raw_total = self.total_tokens.saturating_sub(prev.total_tokens);
        AcpUsage {
            input_tokens,
            output_tokens,
            cached_read_tokens,
            cached_write_tokens,
            thought_tokens,
            total_tokens: raw_total.max(computed_total),
        }
    }

    /// Keep the richer counter for each field so a zeroed final `PromptResult::usage` cannot
    /// clobber a richer `usage_update` snapshot.
    pub fn max_with(&self, other: &AcpUsage) -> AcpUsage {
        AcpUsage {
            input_tokens: self.input_tokens.max(other.input_tokens),
            output_tokens: self.output_tokens.max(other.output_tokens),
            cached_read_tokens: self.cached_read_tokens.max(other.cached_read_tokens),
            cached_write_tokens: self.cached_write_tokens.max(other.cached_write_tokens),
            thought_tokens: self.thought_tokens.max(other.thought_tokens),
            total_tokens: self.total_tokens.max(other.total_tokens),
        }
    }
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

/// Parsed ACP `session/update` payload variants.
#[derive(Debug, Clone)]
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
        turn_usage: Option<AcpUsage>,
    },
}

impl SessionUpdateEvent {
    pub fn session_id(&self) -> &str {
        match self {
            Self::AgentMessageChunk { session_id, .. }
            | Self::AgentThoughtChunk { session_id, .. }
            | Self::ToolCall { session_id, .. }
            | Self::ToolCallUpdate { session_id, .. }
            | Self::UsageUpdate { session_id, .. } => session_id,
        }
    }
}

pub fn parse_session_update(params: &Value) -> Option<SessionUpdateEvent> {
    let session_id = params.get("sessionId")?.as_str()?.to_string();
    let update = params.get("update")?;
    let kind = update.get("sessionUpdate")?.as_str()?;

    match kind {
        "agent_message_chunk" => {
            let text = extract_chunk_text(update).unwrap_or_default();
            Some(SessionUpdateEvent::AgentMessageChunk { session_id, text })
        }
        "agent_thought_chunk" => {
            let text = extract_chunk_text(update).unwrap_or_default();
            Some(SessionUpdateEvent::AgentThoughtChunk { session_id, text })
        }
        "tool_call" => match AcpToolCallInfo::deserialize(update) {
            Ok(info) => Some(SessionUpdateEvent::ToolCall { session_id, info }),
            Err(err) => {
                warn!(session_id = %session_id, "failed to deserialize ACP tool_call update: {err}");
                None
            }
        },
        "tool_call_update" => match AcpToolCallInfo::deserialize(update) {
            Ok(info) => Some(SessionUpdateEvent::ToolCallUpdate { session_id, info }),
            Err(err) => {
                warn!(session_id = %session_id, "failed to deserialize ACP tool_call_update: {err}");
                None
            }
        },
        "usage_update" => {
            let turn_usage = update
                .pointer("/_meta/antigravity/turnUsage")
                .and_then(|v| match AcpUsage::deserialize(v) {
                    Ok(u) => Some(u),
                    Err(err) => {
                        warn!(session_id = %session_id, "failed to deserialize ACP turnUsage: {err}");
                        None
                    }
                });
            Some(SessionUpdateEvent::UsageUpdate {
                session_id,
                turn_usage,
            })
        }
        "config_option_update" => {
            if let Some(opts) = update.get("configOptions")
                && let Err(err) = Vec::<ConfigOption>::deserialize(opts)
            {
                warn!(
                    session_id = %session_id,
                    "failed to deserialize ACP config_option_update configOptions: {err}"
                );
            }
            None
        }
        _ => None,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_delta_matches_exact_step_accounting() {
        // Empirical values observed from live `agy acp` 2-step turn:
        let step1 = AcpUsage {
            input_tokens: 18_815,
            output_tokens: 80,
            cached_read_tokens: 0,
            cached_write_tokens: 0,
            thought_tokens: 46,
            total_tokens: 18_895,
        };
        let step2_cum = AcpUsage {
            input_tokens: 21_730,
            output_tokens: 152,
            cached_read_tokens: 16_350,
            cached_write_tokens: 0,
            thought_tokens: 77,
            total_tokens: 38_232,
        };

        let d1 = step1.saturating_sub(&AcpUsage::default());
        assert_eq!(d1, step1);

        let d2 = step2_cum.saturating_sub(&step1);
        assert_eq!(d2.input_tokens, 2_915);
        assert_eq!(d2.output_tokens, 72);
        assert_eq!(d2.cached_read_tokens, 16_350);
        assert_eq!(d2.thought_tokens, 31);
        // Context window size == input + cacheRead + output == 19,337 (exact match to `used`!)
        assert_eq!(d2.total_tokens, 19_337);
        assert_eq!(d1.total_tokens + d2.total_tokens, step2_cum.total_tokens);
    }

    #[test]
    fn parse_session_update_handles_structured_and_other_variants() {
        let tool_call = parse_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-1",
                "name": "read",
                "args": { "path": "Cargo.toml" },
                "status": "in_progress"
            }
        }));
        match tool_call {
            Some(SessionUpdateEvent::ToolCall { session_id, info }) => {
                assert_eq!(session_id, "s1");
                assert_eq!(info.tool_call_id, "tc-1");
                assert_eq!(info.name, "read");
                assert_eq!(info.args["path"], "Cargo.toml");
                assert_eq!(info.status.as_deref(), Some("in_progress"));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }

        let tool_call_update = parse_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-1",
                "status": "completed",
                "title": "Read Cargo.toml"
            }
        }));
        match tool_call_update {
            Some(SessionUpdateEvent::ToolCallUpdate { session_id, info }) => {
                assert_eq!(session_id, "s1");
                assert_eq!(info.tool_call_id, "tc-1");
                assert_eq!(info.status.as_deref(), Some("completed"));
                assert_eq!(info.title.as_deref(), Some("Read Cargo.toml"));
            }
            other => panic!("expected ToolCallUpdate, got {other:?}"),
        }

        let usage_update = parse_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "usage_update",
                "used": 1200,
                "size": 100000,
                "_meta": {
                    "antigravity": {
                        "turnUsage": {
                            "inputTokens": 1000,
                            "outputTokens": 200,
                            "cachedReadTokens": 500,
                            "thoughtTokens": 50,
                            "totalTokens": 1700
                        }
                    }
                }
            }
        }));
        match usage_update {
            Some(SessionUpdateEvent::UsageUpdate {
                session_id,
                turn_usage,
            }) => {
                assert_eq!(session_id, "s1");
                let u = turn_usage.expect("expected turn_usage");
                assert_eq!(u.input_tokens, 1000);
                assert_eq!(u.output_tokens, 200);
                assert_eq!(u.cached_read_tokens, 500);
                assert_eq!(u.thought_tokens, 50);
                assert_eq!(u.total_tokens, 1700);
            }
            other => panic!("expected UsageUpdate, got {other:?}"),
        }

        let config_update = parse_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "config_option_update",
                "configOptions": [
                    {
                        "id": "model",
                        "name": "Model",
                        "currentValue": "gemini-4-neon",
                        "options": [
                            { "value": "gemini-4-neon", "name": "Gemini 4 Neon" }
                        ]
                    }
                ]
            }
        }));
        assert!(config_update.is_none());

        let other_ev = parse_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "plan_update",
                "steps": [1, 2, 3]
            }
        }));
        assert!(other_ev.is_none());
    }

    #[test]
    fn parse_session_update_rejects_malformed_and_missing_fields() {
        // Malformed tool_call (toolCallId should be a string, not an integer).
        let bad_tool_call = parse_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": 42,
                "name": ["invalid"]
            }
        }));
        assert!(bad_tool_call.is_none());

        // Malformed configOptions payload in config_option_update.
        let bad_config = parse_session_update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "config_option_update",
                "configOptions": "not-an-array"
            }
        }));
        assert!(bad_config.is_none());

        // Missing sessionId.
        let missing_sid = parse_session_update(&json!({
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": "hello"
            }
        }));
        assert!(missing_sid.is_none());
    }
}
