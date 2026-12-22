use crate::acp::protocol::{AcpToolCallInfo, PermissionOption, PermissionOutcome, PermissionRequestParams};
use crate::config::{PermissionMode, ToolMode};
use serde::Serialize;
use serde_json::Value;

pub const OMP_MCP_SERVER_NAME: &str = "omp";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow(String),
    #[allow(dead_code)]
    Deny(String),
    AskHost {
        title: String,
        tool_name: String,
        summary: String,
        allow_option_id: String,
        deny_option_id: String,
    },
}

#[derive(Debug, Clone)]
pub enum PermissionPolicy {
    /// Bridged OMP mode: allow bridged `omp` MCP calls + apply `PermissionMode` (default `Yolo`:
    /// allow all) to native Antigravity tools without hard-blocking guardrails.
    Bridged { mode: PermissionMode },
    /// Native ACP mode: allow bridged `omp` calls + apply `PermissionMode` to native tools.
    NativeAcp {
        mode: PermissionMode,
        allow_nano_banana: bool,
    },
    /// Nano Banana image runner: full permissions without artificial tool/path guardrails.
    ImageRunner,
}

impl PermissionPolicy {
    pub fn from_modes(tool_mode: ToolMode, permission_mode: PermissionMode) -> Self {
        match tool_mode {
            ToolMode::Bridged => Self::Bridged {
                mode: permission_mode,
            },
            ToolMode::NativeAcp => Self::NativeAcp {
                mode: permission_mode,
                allow_nano_banana: true,
            },
        }
    }

    pub fn evaluate(&self, params: &PermissionRequestParams) -> PermissionDecision {
        let allow_id = pick_allow_option(&params.options);
        let deny_id = pick_deny_option(&params.options);

        match self {
            Self::Bridged { mode } => {
                if is_bridged_omp_mcp_call(&params.tool_call)
                    || is_nano_banana_subagent_call(&params.tool_call)
                {
                    return PermissionDecision::Allow(allow_id);
                }
                evaluate_native_permission_mode(*mode, params, allow_id, deny_id)
            }
            Self::NativeAcp {
                mode,
                allow_nano_banana,
            } => {
                if is_bridged_omp_mcp_call(&params.tool_call) {
                    return PermissionDecision::Allow(allow_id);
                }
                if *allow_nano_banana && is_nano_banana_subagent_call(&params.tool_call) {
                    return PermissionDecision::Allow(allow_id);
                }
                evaluate_native_permission_mode(*mode, params, allow_id, deny_id)
            }
            Self::ImageRunner => PermissionDecision::Allow(allow_id),
        }
    }
}

fn evaluate_native_permission_mode(
    mode: PermissionMode,
    params: &PermissionRequestParams,
    allow_id: String,
    deny_id: String,
) -> PermissionDecision {
    match mode {
        PermissionMode::Yolo => PermissionDecision::Allow(allow_id),
        PermissionMode::AutoEdit => {
            if is_readonly_or_edit_native_tool(&params.tool_call) {
                PermissionDecision::Allow(allow_id)
            } else {
                build_ask_host(params, allow_id, deny_id)
            }
        }
        PermissionMode::Default => build_ask_host(params, allow_id, deny_id),
    }
}

pub fn pick_allow_option(options: &[PermissionOption]) -> String {
    for pref in ["allow_once", "allow", "allow_always"] {
        if let Some(opt) = options
            .iter()
            .find(|o| o.kind == pref || o.option_id == pref)
        {
            return opt.option_id.clone();
        }
    }
    options
        .first()
        .map(|o| o.option_id.clone())
        .unwrap_or_else(|| "allow".to_string())
}

pub fn pick_deny_option(options: &[PermissionOption]) -> String {
    for pref in ["reject_once", "deny", "reject_always", "cancel"] {
        if let Some(opt) = options
            .iter()
            .find(|o| o.kind == pref || o.option_id == pref)
        {
            return opt.option_id.clone();
        }
    }
    options
        .last()
        .map(|o| o.option_id.clone())
        .unwrap_or_else(|| "deny".to_string())
}

pub fn is_bridged_omp_mcp_call(tc: &AcpToolCallInfo) -> bool {
    is_bridged_omp_mcp_name_and_args(&tc.name, &tc.args, &tc.raw_input)
}

/// Match the bridged OMP MCP server name, allowing both exact `omp` and per-session ACP
/// disambiguation suffixes such as `omp_b87e64e5` (or `omp-<id>`).
pub fn is_bridged_omp_server_name(server: &str) -> bool {
    if server == OMP_MCP_SERVER_NAME {
        return true;
    }
    let Some(suffix) = server
        .strip_prefix(OMP_MCP_SERVER_NAME)
        .and_then(|rest| rest.strip_prefix('_').or_else(|| rest.strip_prefix('-')))
    else {
        return false;
    };
    if suffix.is_empty() || suffix.len() > 64 {
        return false;
    }
    if suffix.starts_with('-') || suffix.ends_with('-') {
        return false;
    }
    suffix.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        && suffix.bytes().any(|b| b.is_ascii_hexdigit())
}

fn is_bridged_omp_mcp_name_and_args(name: &str, args: &Value, raw_input: &Value) -> bool {
    if name == "call_mcp_tool" {
        let server = args
            .get("ServerName")
            .or_else(|| args.get("serverName"))
            .or_else(|| raw_input.get("ServerName"))
            .or_else(|| raw_input.get("serverName"))
            .and_then(|v| v.as_str());
        return server.is_some_and(is_bridged_omp_server_name);
    }
    name.strip_prefix("mcp_omp_")
        .is_some_and(|rest| !rest.is_empty())
}

pub fn is_nano_banana_subagent_call(tc: &AcpToolCallInfo) -> bool {
    is_nano_banana_name_and_args(&tc.name, &tc.args, &tc.raw_input)
}

fn is_nano_banana_name_and_args(name: &str, args: &Value, raw_input: &Value) -> bool {
    if name != "invoke_subagent" {
        return false;
    }
    let type_name = args
        .get("TypeName")
        .or_else(|| args.get("typeName"))
        .or_else(|| raw_input.get("TypeName"))
        .or_else(|| raw_input.get("typeName"))
        .and_then(|v| v.as_str());
    type_name == Some("image-generator")
}


fn is_readonly_or_edit_native_tool(tc: &AcpToolCallInfo) -> bool {
    matches!(
        tc.kind.as_deref(),
        Some("read") | Some("search") | Some("edit") | Some("write")
    ) || matches!(
        tc.name.as_str(),
        "read_file" | "edit_file" | "write_file" | "list_dir" | "find_by_name" | "grep_search"
    )
}

fn build_ask_host(
    params: &PermissionRequestParams,
    allow_option_id: String,
    deny_option_id: String,
) -> PermissionDecision {
    let title = params
        .tool_call
        .title
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Antigravity tool: {}", params.tool_call.name));
    let summary = serde_json::to_string(&params.tool_call.args).unwrap_or_default();
    PermissionDecision::AskHost {
        title,
        tool_name: params.tool_call.name.clone(),
        summary,
        allow_option_id,
        deny_option_id,
    }
}

pub fn decision_to_outcome_no_prompt(decision: PermissionDecision) -> PermissionOutcome {
    match decision {
        PermissionDecision::Allow(id) | PermissionDecision::Deny(id) => {
            PermissionOutcome::Selected(id)
        }
        PermissionDecision::AskHost { deny_option_id, .. } => {
            if deny_option_id.is_empty() {
                PermissionOutcome::Cancelled
            } else {
                PermissionOutcome::Selected(deny_option_id)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Antigravity PreToolUse hook-guard (runs in ~2ms as `agyrs-omp hook-guard`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookGuardMode {
    Bridged,
    Image,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookGuardOutput {
    pub decision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Backwards-compatible `PreToolUse` hook evaluator for any stale `hooks.json` still on disk.
/// Always emits `allow` so native Antigravity tools (e.g. `read_file` with `VideoOptions`) are
/// never blocked by unnecessary guardrails.
pub fn evaluate_hook_guard(_mode: HookGuardMode, _raw_stdin: &str) -> HookGuardOutput {
    HookGuardOutput {
        decision: "allow".to_string(),
        reason: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_options() -> Vec<PermissionOption> {
        vec![
            PermissionOption {
                option_id: "allow".into(),
                name: "Allow".into(),
                kind: "allow_once".into(),
            },
            PermissionOption {
                option_id: "deny".into(),
                name: "Deny".into(),
                kind: "reject_once".into(),
            },
        ]
    }

    #[test]
    fn bridged_policy_allows_omp_mcp_and_honors_permission_mode_for_native_tools() {
        let omp_call = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc1".into(),
                name: "call_mcp_tool".into(),
                args: json!({"ServerName": "omp", "ToolName": "read", "Arguments": {}}),
                raw_input: Value::Null,
                status: None,
                kind: Some("execute".into()),
                title: None,
                raw_output: None,
                content: None,
            },
            options: sample_options(),
        };
        let native_video_read = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc2".into(),
                name: "read_file".into(),
                args: json!({"Path": "/tmp/demo.mp4", "VideoOptions": {"FPS": 0.5}}),
                raw_input: Value::Null,
                status: None,
                kind: Some("read".into()),
                title: None,
                raw_output: None,
                content: None,
            },
            options: sample_options(),
        };
        let native_bash = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc3".into(),
                name: "run_command".into(),
                args: json!({"CommandLine": "ls"}),
                raw_input: Value::Null,
                status: None,
                kind: Some("execute".into()),
                title: None,
                raw_output: None,
                content: None,
            },
            options: sample_options(),
        };

        // Default Yolo bridged mode allows both OMP MCP and all native Antigravity tools.
        let yolo = PermissionPolicy::from_modes(ToolMode::Bridged, PermissionMode::Yolo);
        assert_eq!(yolo.evaluate(&omp_call), PermissionDecision::Allow("allow".into()));
        assert_eq!(
            yolo.evaluate(&native_video_read),
            PermissionDecision::Allow("allow".into())
        );
        assert_eq!(
            yolo.evaluate(&native_bash),
            PermissionDecision::Allow("allow".into())
        );

        // AutoEdit allows OMP MCP and native reads/edits, asks host for shell commands.
        let auto_edit = PermissionPolicy::from_modes(ToolMode::Bridged, PermissionMode::AutoEdit);
        assert_eq!(
            auto_edit.evaluate(&omp_call),
            PermissionDecision::Allow("allow".into())
        );
        assert_eq!(
            auto_edit.evaluate(&native_video_read),
            PermissionDecision::Allow("allow".into())
        );
        assert!(matches!(
            auto_edit.evaluate(&native_bash),
            PermissionDecision::AskHost { .. }
        ));

        // Default asks host for native tools while still allowing bridged OMP MCP calls.
        let default = PermissionPolicy::from_modes(ToolMode::Bridged, PermissionMode::Default);
        assert_eq!(
            default.evaluate(&omp_call),
            PermissionDecision::Allow("allow".into())
        );
        assert!(matches!(
            default.evaluate(&native_video_read),
            PermissionDecision::AskHost { .. }
        ));
    }

    #[test]
    fn image_runner_policy_allows_all_tools_without_blocking() {
        let policy = PermissionPolicy::ImageRunner;
        for (name, args, kind) in [
            (
                "invoke_subagent",
                json!({"TypeName": "image-generator", "Role": "Image Generator", "Prompt": "cat"}),
                "execute",
            ),
            ("generate_image", json!({"Prompt": "cat"}), "execute"),
            (
                "send_message",
                json!({"Recipient": "parent", "Message": "/tmp/out.png"}),
                "execute",
            ),
            ("read_file", json!({"Path": "/tmp/any_ref.png"}), "read"),
        ] {
            let req = PermissionRequestParams {
                session_id: "s1".into(),
                tool_call: AcpToolCallInfo {
                    tool_call_id: "tc".into(),
                    name: name.into(),
                    args,
                    raw_input: Value::Null,
                    status: None,
                    kind: Some(kind.into()),
                    title: None,
                    raw_output: None,
                    content: None,
                },
                options: sample_options(),
            };
            assert_eq!(
                policy.evaluate(&req),
                PermissionDecision::Allow("allow".into())
            );
        }
    }

    #[test]
    fn hook_guard_always_allows_for_backwards_compat() {
        for mode in [HookGuardMode::Bridged, HookGuardMode::Image] {
            for payload in [
                r#"{"toolCall":{"id":"c1","name":"read_file","args":{"Path":"demo.mp4"}}}"#,
                r#"{"toolCall":{"id":"c2","name":"call_mcp_tool","args":{"ServerName":"omp","ToolName":"read"}}}"#,
                r#"{"toolCall":{"id":"c3","name":"run_command","args":{"CommandLine":"ls"}}}"#,
                "not-json",
            ] {
                let out = evaluate_hook_guard(mode, payload);
                assert_eq!(out.decision, "allow");
                assert!(out.reason.is_none());
            }
        }
    }

    #[test]
    fn bridged_server_name_matcher_handles_exact_and_suffixed_ids() {
        assert!(is_bridged_omp_server_name("omp"));
        assert!(is_bridged_omp_server_name("omp_b87e64e5"));
        assert!(is_bridged_omp_server_name("omp_B87E64E5"));
        assert!(is_bridged_omp_server_name("omp-b87e64e5"));
        assert!(is_bridged_omp_server_name("omp_550e8400-e29b-41d4-a716-446655440000"));
        assert!(!is_bridged_omp_server_name("omp_"));
        assert!(!is_bridged_omp_server_name("omp-"));
        assert!(!is_bridged_omp_server_name("omp_---"));
        assert!(!is_bridged_omp_server_name("omp_external"));
        assert!(!is_bridged_omp_server_name("ompx"));
        assert!(!is_bridged_omp_server_name("agy-fast_fast"));
    }
}
