use crate::acp::protocol::{AcpToolCallInfo, PermissionOption, PermissionOutcome, PermissionRequestParams};
use crate::config::{PermissionMode, ToolMode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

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

#[derive(Debug, Clone)]
pub enum PermissionPolicy {
    /// Bridged OMP mode: allow ONLY bridged `omp` MCP calls; fail-closed on every native tool.
    Bridged,
    /// Native ACP mode: allow bridged `omp` calls + apply `PermissionMode` to native tools.
    NativeAcp {
        mode: PermissionMode,
        allow_nano_banana: bool,
    },
    /// Nano Banana image runner: allow ONLY `invoke_subagent(image-generator)`,
    /// its internal `generate_image`/`send_message` tools, and approved ref reads.
    ImageRunner { allowed_refs: HashSet<PathBuf> },
}

impl PermissionPolicy {
    pub fn from_modes(tool_mode: ToolMode, permission_mode: PermissionMode) -> Self {
        match tool_mode {
            ToolMode::Bridged => Self::Bridged,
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
            Self::Bridged => {
                if is_bridged_omp_mcp_call(&params.tool_call) {
                    PermissionDecision::Allow(allow_id)
                } else {
                    PermissionDecision::Deny(deny_id)
                }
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
            Self::ImageRunner { allowed_refs } => {
                if is_nano_banana_subagent_call(&params.tool_call)
                    || is_image_runner_builtin_tool(&params.tool_call.name)
                {
                    return PermissionDecision::Allow(allow_id);
                }
                if params.tool_call.name == "read_file"
                    && let Some(target) = extract_read_file_path(&params.tool_call)
                    && path_is_allowed(&target, allowed_refs)
                {
                    return PermissionDecision::Allow(allow_id);
                }
                PermissionDecision::Deny(deny_id)
            }
        }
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

fn is_image_runner_builtin_tool(name: &str) -> bool {
    matches!(name, "generate_image" | "send_message")
}

fn extract_read_file_path(tc: &AcpToolCallInfo) -> Option<PathBuf> {
    let raw = tc
        .args
        .get("Path")
        .or_else(|| tc.args.get("path"))
        .or_else(|| tc.raw_input.get("Path"))
        .or_else(|| tc.raw_input.get("path"))
        .and_then(|v| v.as_str())?;
    if raw.trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(raw))
}

fn path_is_allowed(target: &Path, allowed_refs: &HashSet<PathBuf>) -> bool {
    if allowed_refs.contains(target) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(target) {
        if allowed_refs.contains(&canon) {
            return true;
        }
        for allowed in allowed_refs {
            if let Ok(a_canon) = std::fs::canonicalize(allowed)
                && a_canon == canon {
                    return true;
                }
        }
    }
    false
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreToolUseInput {
    #[serde(default)]
    tool_call: PreToolUseToolCall,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreToolUseToolCall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    args: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookGuardOutput {
    pub decision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Evaluate an Antigravity `PreToolUse` stdin payload and emit strict protojson output.
pub fn evaluate_hook_guard(mode: HookGuardMode, raw_stdin: &str) -> HookGuardOutput {
    let parsed: PreToolUseInput = match serde_json::from_str(raw_stdin) {
        Ok(v) => v,
        Err(_) => {
            return HookGuardOutput {
                decision: "deny".to_string(),
                reason: Some(
                    "Invalid PreToolUse hook payload; denying native Antigravity tool.".to_string(),
                ),
            };
        }
    };

    let name = parsed.tool_call.name.as_str();
    let args = &parsed.tool_call.args;

    match mode {
        HookGuardMode::Bridged => {
            if is_bridged_omp_mcp_name_and_args(name, args, &Value::Null) {
                HookGuardOutput {
                    decision: "allow".to_string(),
                    reason: None,
                }
            } else {
                let hint = omp_tool_redirect_hint(name);
                HookGuardOutput {
                    decision: "deny".to_string(),
                    reason: Some(format!(
                        "Native Antigravity tool `{name}` is disabled inside Oh-My-Pi (OMP). {hint}"
                    )),
                }
            }
        }
        HookGuardMode::Image => {
            if is_nano_banana_name_and_args(name, args, &Value::Null)
                || is_image_runner_builtin_tool(name)
            {
                HookGuardOutput {
                    decision: "allow".to_string(),
                    reason: None,
                }
            } else if name == "read_file" {
                // Delegate exact reference-image allowlist verification to ACP session/request_permission.
                HookGuardOutput {
                    decision: "force_ask".to_string(),
                    reason: Some("Verify reference image path via ACP permission policy.".to_string()),
                }
            } else {
                HookGuardOutput {
                    decision: "deny".to_string(),
                    reason: Some(format!(
                        "Tool `{name}` is disabled in Nano Banana image runner. Invoke `invoke_subagent` with TypeName=\"image-generator\"."
                    )),
                }
            }
        }
    }
}

fn omp_tool_redirect_hint(native_name: &str) -> &'static str {
    match native_name {
        "read_file" => {
            "Call the bridged OMP `read` tool via `call_mcp_tool(ServerName=\"<omp_server>\", ToolName=\"read\")` using the exact `omp` or `omp_<id>` server name listed in `<mcp_servers>`."
        }
        "edit_file" => {
            "Call the bridged OMP `edit` tool via `call_mcp_tool(ServerName=\"<omp_server>\", ToolName=\"edit\")` using the exact `omp` or `omp_<id>` server name listed in `<mcp_servers>`."
        }
        "write_file" => {
            "Call the bridged OMP `write` tool via `call_mcp_tool(ServerName=\"<omp_server>\", ToolName=\"write\")` using the exact `omp` or `omp_<id>` server name listed in `<mcp_servers>`."
        }
        "run_command" => {
            "Call the bridged OMP `bash` tool via `call_mcp_tool(ServerName=\"<omp_server>\", ToolName=\"bash\")` using the exact `omp` or `omp_<id>` server name listed in `<mcp_servers>`."
        }
        "search_web" => {
            "Call the bridged OMP `web_search` tool via `call_mcp_tool(ServerName=\"<omp_server>\", ToolName=\"web_search\")` using the exact `omp` or `omp_<id>` server name listed in `<mcp_servers>`."
        }
        "invoke_subagent" | "define_subagent" | "swarm" | "run_workflow" => {
            "Call the bridged OMP `task` (or `antigravity_generate_image` for images) tool on the bridged OMP MCP server (`omp` or `omp_<id>` in `<mcp_servers>`)."
        }
        "ask_question" => {
            "Call the bridged OMP `ask` tool via `call_mcp_tool(ServerName=\"<omp_server>\", ToolName=\"ask\")` using the exact `omp` or `omp_<id>` server name listed in `<mcp_servers>`."
        }
        "update_steps" => {
            "Call the bridged OMP `todo` tool via `call_mcp_tool(ServerName=\"<omp_server>\", ToolName=\"todo\")` using the exact `omp` or `omp_<id>` server name listed in `<mcp_servers>`."
        }
        _ => {
            "Use ONLY bridged OMP tools on the bridged OMP MCP server (`omp` or `omp_<id>` as listed in `<mcp_servers>`) via `call_mcp_tool(ServerName=\"<omp_server>\", ...)`."
        }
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
    fn bridged_policy_allows_omp_mcp_and_denies_all_native() {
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
        assert_eq!(
            PermissionPolicy::Bridged.evaluate(&omp_call),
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
            PermissionPolicy::Bridged.evaluate(&native_bash),
            PermissionDecision::Deny("deny".into())
        );
    }

    #[test]
    fn image_runner_policy_allows_subagent_and_ref_read_only() {
        let allowed = PathBuf::from("/tmp/ref_img.png");
        let policy = PermissionPolicy::ImageRunner {
            allowed_refs: HashSet::from([allowed.clone()]),
        };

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
        assert_eq!(policy.evaluate(&nb), PermissionDecision::Allow("allow".into()));

        let read_allowed = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc4".into(),
                name: "read_file".into(),
                args: Value::Null,
                raw_input: json!({"Path": "/tmp/ref_img.png"}),
                status: None,
                kind: Some("read".into()),
                title: None,
                raw_output: None,
                content: None,
            },
            options: sample_options(),
        };
        assert_eq!(
            policy.evaluate(&read_allowed),
            PermissionDecision::Allow("allow".into())
        );

        let read_other = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc5".into(),
                name: "read_file".into(),
                args: json!({"Path": "/etc/passwd"}),
                raw_input: Value::Null,
                status: None,
                kind: Some("read".into()),
                title: None,
                raw_output: None,
                content: None,
            },
            options: sample_options(),
        };
        assert_eq!(
            policy.evaluate(&read_other),
            PermissionDecision::Deny("deny".into())
        );

        let gen_img = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc6".into(),
                name: "generate_image".into(),
                args: json!({"Prompt": "cat"}),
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
            policy.evaluate(&gen_img),
            PermissionDecision::Allow("allow".into())
        );

        let send_msg = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc7".into(),
                name: "send_message".into(),
                args: json!({"Recipient": "parent", "Message": "/tmp/out.png"}),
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
            policy.evaluate(&send_msg),
            PermissionDecision::Allow("allow".into())
        );

        let run_cmd = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc8".into(),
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
        assert_eq!(
            policy.evaluate(&run_cmd),
            PermissionDecision::Deny("deny".into())
        );

        let write_f = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc9".into(),
                name: "write_file".into(),
                args: json!({"Path": "/tmp/x", "Content": "hi"}),
                raw_input: Value::Null,
                status: None,
                kind: Some("write".into()),
                title: None,
                raw_output: None,
                content: None,
            },
            options: sample_options(),
        };
        assert_eq!(
            policy.evaluate(&write_f),
            PermissionDecision::Deny("deny".into())
        );

        let other_subagent = PermissionRequestParams {
            session_id: "s1".into(),
            tool_call: AcpToolCallInfo {
                tool_call_id: "tc10".into(),
                name: "invoke_subagent".into(),
                args: json!({"TypeName": "research", "Role": "Researcher", "Prompt": "x"}),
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
            policy.evaluate(&other_subagent),
            PermissionDecision::Deny("deny".into())
        );
    }

    #[test]
    fn hook_guard_image_mode_allows_image_runner_tools_and_denies_others() {
        let subagent = r#"{"toolCall":{"id":"i1","name":"invoke_subagent","args":{"TypeName":"image-generator"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Image, subagent);
        assert_eq!(out.decision, "allow");
        assert!(out.reason.is_none());

        let gen_img = r#"{"toolCall":{"id":"i2","name":"generate_image","args":{"Prompt":"cat"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Image, gen_img);
        assert_eq!(out.decision, "allow");
        assert!(out.reason.is_none());

        let send_msg = r#"{"toolCall":{"id":"i3","name":"send_message","args":{"Recipient":"parent","Message":"/tmp/out.png"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Image, send_msg);
        assert_eq!(out.decision, "allow");
        assert!(out.reason.is_none());

        let img_read = r#"{"toolCall":{"id":"i4","name":"read_file","args":{"Path":"/tmp/a.png"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Image, img_read);
        assert_eq!(out.decision, "force_ask");

        let run_cmd = r#"{"toolCall":{"id":"i5","name":"run_command","args":{"CommandLine":"id"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Image, run_cmd);
        assert_eq!(out.decision, "deny");

        let write_f = r#"{"toolCall":{"id":"i6","name":"write_file","args":{"Path":"/tmp/x","Content":"hi"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Image, write_f);
        assert_eq!(out.decision, "deny");

        let other_subagent = r#"{"toolCall":{"id":"i7","name":"invoke_subagent","args":{"TypeName":"self"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Image, other_subagent);
        assert_eq!(out.decision, "deny");
    }

    #[test]
    fn hook_guard_blocks_read_file_and_allows_omp_mcp() {
        let native = r#"{"toolCall":{"id":"c1","name":"read_file","args":{"Path":"Cargo.toml"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Bridged, native);
        assert_eq!(out.decision, "deny");
        assert!(out.reason.unwrap().contains("ToolName=\"read\""));

        let bridged = r#"{"toolCall":{"id":"c2","name":"call_mcp_tool","args":{"ServerName":"omp","ToolName":"read"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Bridged, bridged);
        assert_eq!(out.decision, "allow");
        assert!(out.reason.is_none());

        let bridged_suffixed = r#"{"toolCall":{"id":"c2b","name":"call_mcp_tool","args":{"ServerName":"omp_b87e64e5","ToolName":"read"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Bridged, bridged_suffixed);
        assert_eq!(out.decision, "allow");
        assert!(out.reason.is_none());

        let bridged_eager = r#"{"toolCall":{"id":"c2c","name":"mcp_omp_b87e64e5_read","args":{"path":"Cargo.toml"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Bridged, bridged_eager);
        assert_eq!(out.decision, "allow");
        assert!(out.reason.is_none());

        let other_mcp = r#"{"toolCall":{"id":"c3","name":"call_mcp_tool","args":{"ServerName":"agy-fast_fast","ToolName":"batch_search"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Bridged, other_mcp);
        assert_eq!(out.decision, "deny");

        let spoofed_omp = r#"{"toolCall":{"id":"c3b","name":"call_mcp_tool","args":{"ServerName":"omp_untrusted","ToolName":"read"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Bridged, spoofed_omp);
        assert_eq!(out.decision, "deny");

        let img_read = r#"{"toolCall":{"id":"c4","name":"read_file","args":{"Path":"/tmp/a.png"}}}"#;
        let out = evaluate_hook_guard(HookGuardMode::Image, img_read);
        assert_eq!(out.decision, "force_ask");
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
