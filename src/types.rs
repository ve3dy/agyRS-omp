use crate::acp::protocol::AcpUsage;
use crate::mcp::bridge::OmpToolDef;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnRequest {
    pub turn_id: String,
    pub session_id: String,
    pub model_id: String,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub disable_reasoning: bool,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<Value>,
    /// When true, reuse the last cached system prompt for `session_id` (JS IPC delta optimization).
    #[serde(default)]
    pub use_cached_system_prompt: bool,
    #[serde(default)]
    pub tools: Option<Vec<OmpToolDef>>,
    /// When true, reuse the last cached tools for `session_id` (JS IPC delta optimization).
    #[serde(default)]
    pub use_cached_tools: bool,
    #[serde(default)]
    pub tool_choice: Option<Value>,
    /// When true (e.g. one-shot OMP subagent/title/compaction without explicit sessionId),
    /// close the ACP session immediately after the turn completes.
    #[serde(default)]
    pub ephemeral: bool,
    #[serde(default)]
    pub messages: Vec<Value>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnStreamEvent {
    ThinkingDelta {
        turn_id: String,
        delta: String,
    },
    TextDelta {
        turn_id: String,
        delta: String,
    },
    ToolCall {
        turn_id: String,
        id: String,
        name: String,
        arguments: Value,
    },
    TurnProgress {
        turn_id: String,
        phase: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
    },
    Usage {
        turn_id: String,
        usage: AcpUsage,
    },
    Done {
        turn_id: String,
        stop_reason: String,
        usage: AcpUsage,
    },
    Error {
        turn_id: String,
        message: String,
        aborted: bool,
    },
}

/// Typed outbound IPC events emitted from `Runtime` to the Node plugin host.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum OutboundEvent {
    TurnEvent {
        payload: TurnStreamEvent,
    },
    PermissionRequest {
        #[serde(rename = "permissionId")]
        permission_id: String,
        title: String,
        #[serde(rename = "toolName")]
        tool_name: String,
        summary: String,
    },
    AccountSwitched {
        from: String,
        to: String,
        reason: String,
        automatic: bool,
        #[serde(rename = "cooldownSecs", skip_serializing_if = "Option::is_none")]
        cooldown_secs: Option<u64>,
    },
    UpdateStatus {
        state: String,
        #[serde(rename = "currentVersion")]
        current_version: String,
        #[serde(rename = "latestVersion")]
        latest_version: String,
        message: String,
        #[serde(rename = "restartRequired")]
        restart_required: bool,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigPatch {
    pub tool_mode: Option<String>,
    pub permission_mode: Option<String>,
    pub image_model: Option<String>,
    pub batch_coalesce_ms: Option<u64>,
    pub tool_call_timeout_secs: Option<u64>,
    pub idle_stall_timeout_secs: Option<u64>,
    pub isolate_gemini_dir: Option<bool>,
    pub auto_failover: Option<bool>,
    pub failover_cooldown_secs: Option<u64>,
}
