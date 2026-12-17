use crate::acp::protocol::{AcpToolCallInfo, PermissionOption, PermissionRequestParams};
use crate::config::{PermissionMode, ToolMode};
use serde_json::{Value, json};

pub const OMP_MCP_SERVER_NAME: &str = "omp";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow(String),
    Deny(String),
    AskHost {
        title: String,
        tool_name: String,
        summary: String,
        allow_option_id: String,
        deny_option_id: String,
    },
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
    if tc.name == "call_mcp_tool" {
        let server = tc
            .args
            .get("ServerName")
            .or_else(|| tc.raw_input.get("ServerName"))
            .and_then(|v| v.as_str());
        return server == Some(OMP_MCP_SERVER_NAME);
    }
    // Also handle eager-named `mcp_omp_*` if ACP server exposes MCP tools eagerly
    tc.name.starts_with("mcp_omp_")
}

pub fn is_nano_banana_subagent_call(tc: &AcpToolCallInfo) -> bool {
    if tc.name != "invoke_subagent" {
        return false;
    }
    let type_name = tc
        .args
        .get("TypeName")
        .or_else(|| tc.raw_input.get("TypeName"))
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

pub fn evaluate_permission(
    params: &PermissionRequestParams,
    tool_mode: ToolMode,
    permission_mode: PermissionMode,
    allow_nano_banana_direct: bool,
) -> PermissionDecision {
    let allow_id = pick_allow_option(&params.options);
    let deny_id = pick_deny_option(&params.options);

    // 1. Always allow bridged `omp` MCP calls in ACP — OMP itself performs approval & execution.
    if is_bridged_omp_mcp_call(&params.tool_call) {
        return PermissionDecision::Allow(allow_id);
    }

    // 2. Allow Antigravity's Nano Banana `image-generator` subagent when explicitly enabled.
    if allow_nano_banana_direct && is_nano_banana_subagent_call(&params.tool_call) {
        return PermissionDecision::Allow(allow_id);
    }

    // 3. In `bridged` mode, fail-closed on all native Antigravity tools so OMP owns the workspace.
    if tool_mode == ToolMode::Bridged {
        return PermissionDecision::Deny(deny_id);
    }

    // 4. In `native-acp` mode, apply configured permission policy.
    match permission_mode {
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

pub fn permission_response_json(option_id: &str) -> Value {
    json!({
        "outcome": {
            "outcome": "selected",
            "optionId": option_id
        }
    })
}

pub fn permission_cancelled_json() -> Value {
    json!({
        "outcome": {
            "outcome": "cancelled"
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn bridged_mode_allows_omp_mcp_and_denies_native() {
        let omp_call = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc1".into(),
                name: "call_mcp_tool".into(),
                args: json!({"ServerName": "omp", "ToolName": "omp_read", "Arguments": {}}),
                raw_input: Value::Null,
                status: None,
                kind: Some("execute".into()),
                title: None,
                raw_output: None,
                content: None,
            },
            options: sample_options(),
        };
        assert_eq!(
            evaluate_permission(&omp_call, ToolMode::Bridged, PermissionMode::Default, false),
            PermissionDecision::Allow("allow".into())
        );

        let native_bash = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc2".into(),
                name: "run_command".into(),
                args: json!({"CommandLine": "rm -rf /"}),
                raw_input: Value::Null,
                status: None,
                kind: Some("execute".into()),
                title: None,
                raw_output: None,
                content: None,
            },
            options: sample_options(),
        };
        assert_eq!(
            evaluate_permission(
                &native_bash,
                ToolMode::Bridged,
                PermissionMode::Yolo,
                false
            ),
            PermissionDecision::Deny("deny".into())
        );
    }

    #[test]
    fn nano_banana_subagent_is_allowed_when_enabled() {
        let nb = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc3".into(),
                name: "invoke_subagent".into(),
                args: json!({"TypeName": "image-generator", "Role": "Image Generator", "Prompt": "cat"}),
                raw_input: Value::Null,
                status: None,
                kind: Some("execute".into()),
                title: None,
                raw_output: None,
                content: None,
            },
            options: sample_options(),
        };
        assert_eq!(
            evaluate_permission(&nb, ToolMode::Bridged, PermissionMode::Default, true),
            PermissionDecision::Allow("allow".into())
        );
    }
}
