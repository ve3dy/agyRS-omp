use crate::acp::protocol::AcpUsage;
use crate::config::ToolMode;
use crate::mcp::bridge::{OmpToolDef, hash_json_value};
use serde_json::{Value, json};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Google Cloud Code's consumer OAuth endpoint rejects requests whose appended system
/// prompt contains OMP's default identity phrasing with HTTP 429 RESOURCE_EXHAUSTED,
/// and `agy acp` retries that 429 indefinitely without emitting an ACP error.
const BLOCKED_OMP_IDENTITY: &str = "omp's trusted coding assistant";
const SAFE_OMP_IDENTITY: &str = "the trusted coding assistant for omp";

/// Total byte budget for `<omp_conversation_history>` replayed on a fresh/reconnected ACP session.
/// Keeps history well below Antigravity's per-turn prompt truncation cap so the newest turns and
/// the user's latest message are never tail-truncated.
const MAX_HISTORY_TRANSCRIPT_BYTES: usize = 48_000;
const MAX_HISTORY_MESSAGE_BYTES: usize = 8_000;
const MAX_HISTORY_TOOL_RESULT_BYTES: usize = 3_000;
const MAX_HISTORY_TOOL_ARGS_BYTES: usize = 1_000;

/// Tracks cumulative ACP `turnUsage` within a single `session/prompt` and yields exact per-step
/// deltas for each OMP assistant turn (intermediate `toolUse` turns and final `stop` turn).
#[derive(Debug, Clone, Default)]
pub struct UsageTracker {
    latest_cumulative: AcpUsage,
    reported_cumulative: AcpUsage,
}

impl UsageTracker {
    pub fn observe_cumulative(&mut self, usage: &AcpUsage) {
        self.latest_cumulative = self.latest_cumulative.max_with(usage);
    }

    pub fn peek_delta(&self) -> AcpUsage {
        self.latest_cumulative
            .saturating_sub(&self.reported_cumulative)
    }

    pub fn take_delta(&mut self, final_usage: Option<&AcpUsage>) -> AcpUsage {
        if let Some(u) = final_usage {
            self.latest_cumulative = self.latest_cumulative.max_with(u);
        }
        let delta = self
            .latest_cumulative
            .saturating_sub(&self.reported_cumulative);
        self.reported_cumulative = self.latest_cumulative.clone();
        delta
    }
}

/// Pure, incremental conversation synchronization tracker between OMP's full `context.messages`
/// array and an incremental ACP session trajectory.
#[derive(Debug, Clone, Default)]
pub struct ConversationSync {
    synced_hashes: Vec<u64>,
}

impl ConversationSync {
    pub fn new() -> Self {
        Self {
            synced_hashes: Vec::new(),
        }
    }

    /// Verify that `messages[..synced_len]` matches what was previously synced to this ACP session.
    /// Uses per-message structural hashing without allocating serialized JSON strings.
    pub fn prefix_matches(&self, messages: &[Value]) -> bool {
        if self.synced_hashes.len() > messages.len() {
            return false;
        }
        for (expected, msg) in self.synced_hashes.iter().zip(messages.iter()) {
            if hash_message(msg) != *expected {
                return false;
            }
        }
        true
    }

    /// Record all messages up to `messages.len()` as synced.
    pub fn commit(&mut self, messages: &[Value]) {
        let start = self.synced_hashes.len().min(messages.len());
        if start < self.synced_hashes.len() {
            self.synced_hashes.truncate(start);
        }
        for msg in &messages[start..] {
            self.synced_hashes.push(hash_message(msg));
        }
    }

    /// Slice of messages not yet synced to the ACP session.
    pub fn unsynced<'a>(&self, messages: &'a [Value]) -> &'a [Value] {
        let n = self.synced_hashes.len();
        if n <= messages.len() {
            &messages[n..]
        } else {
            &[]
        }
    }

    /// Build ACP `session/prompt` content blocks for the next turn.
    /// - Fresh session (`synced_len == 0`) with prior history: serializes prior turns inside
    ///   `<omp_conversation_history>` before sending the latest message with full media blocks.
    /// - Continuing synced session (`synced_len > 0`): skips already-produced `assistant` messages
    ///   (so the assistant's own prior replies are NEVER echoed back as user prompts!) and sends
    ///   only genuinely new user / non-assistant messages.
    pub fn build_prompt_blocks(
        &self,
        messages: &[Value],
        tool_choice: Option<&Value>,
    ) -> Vec<Value> {
        let unsynced = self.unsynced(messages);
        let mut blocks = Vec::new();

        if self.synced_hashes.is_empty() && unsynced.len() > 1 {
            let transcript = build_history_transcript(
                &unsynced[..unsynced.len() - 1],
                MAX_HISTORY_TRANSCRIPT_BYTES,
            );
            blocks.push(json!({ "type": "text", "text": transcript }));
            if let Some(last) = unsynced.last() {
                append_message_as_acp_blocks(&mut blocks, last);
            }
        } else if !self.synced_hashes.is_empty() {
            // Skip leading assistant turns that were produced by this very ACP session so we never
            // echo the model's own answer back to it as a user message!
            let mut skipped_leading_assistant = true;
            for m in unsynced {
                let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
                if skipped_leading_assistant && role == "assistant" {
                    continue;
                }
                skipped_leading_assistant = false;
                if role == "assistant" {
                    // Only serialize an assistant message if it appeared *after* a new user message
                    // (e.g. injected mid-stream by OMP); tag it clearly instead of pretending it's user text.
                    let mut s = String::new();
                    append_transcript_message(&mut s, m);
                    if !s.is_empty() {
                        blocks.push(json!({ "type": "text", "text": s }));
                    }
                } else {
                    append_message_as_acp_blocks(&mut blocks, m);
                }
            }
        } else {
            for m in unsynced {
                append_message_as_acp_blocks(&mut blocks, m);
            }
        }

        if let Some(directive) = format_tool_choice_directive(tool_choice) {
            blocks.push(json!({ "type": "text", "text": directive }));
        }

        if blocks.is_empty() {
            blocks.push(json!({ "type": "text", "text": "Continue." }));
        }
        blocks
    }
}

pub fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

pub fn hash_message(m: &Value) -> u64 {
    let mut h = DefaultHasher::new();
    if let Some(role) = m.get("role").and_then(|v| v.as_str()) {
        "role".hash(&mut h);
        role.hash(&mut h);
    }
    if let Some(tc_id) = m.get("toolCallId").and_then(|v| v.as_str()) {
        "toolCallId".hash(&mut h);
        tc_id.hash(&mut h);
    }
    if let Some(tool_name) = m.get("toolName").and_then(|v| v.as_str()) {
        "toolName".hash(&mut h);
        tool_name.hash(&mut h);
    }
    if let Some(is_error) = m.get("isError").and_then(|v| v.as_bool()) {
        "isError".hash(&mut h);
        is_error.hash(&mut h);
    }
    if let Some(command) = m.get("command").and_then(|v| v.as_str()) {
        "command".hash(&mut h);
        command.hash(&mut h);
    }
    if let Some(output) = m.get("output").and_then(|v| v.as_str()) {
        "output".hash(&mut h);
        output.hash(&mut h);
    }
    if let Some(summary) = m.get("summary").and_then(|v| v.as_str()) {
        "summary".hash(&mut h);
        summary.hash(&mut h);
    }
    if let Some(ts) = m.get("timestamp").and_then(|v| v.as_u64()) {
        "timestamp".hash(&mut h);
        ts.hash(&mut h);
    }
    if let Some(content) = m.get("content") {
        "content".hash(&mut h);
        hash_json_value(content, &mut h);
    }
    h.finish()
}

pub fn extract_system_prompt_text(val: Option<&Value>) -> Option<String> {
    let val = val?;
    match val {
        Value::String(s) => {
            if s.trim().is_empty() {
                None
            } else {
                Some(s.clone())
            }
        }
        Value::Array(arr) => {
            let mut parts = Vec::new();
            for item in arr {
                if let Some(s) = item.as_str() {
                    if !s.trim().is_empty() {
                        parts.push(s.to_string());
                    }
                } else if let Some(t) = item.get("text").and_then(|v| v.as_str())
                    && !t.trim().is_empty() {
                        parts.push(t.to_string());
                    }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n\n"))
            }
        }
        Value::Object(obj) => obj
            .get("text")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string()),
        _ => None,
    }
}

pub fn sanitize_system_prompt_for_agy(prompt: &str) -> String {
    let lower = prompt.to_ascii_lowercase();
    let mut out = String::with_capacity(prompt.len());
    let mut last = 0;
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find(BLOCKED_OMP_IDENTITY) {
        let idx = search_from + rel;
        out.push_str(&prompt[last..idx]);
        out.push_str(SAFE_OMP_IDENTITY);
        last = idx + BLOCKED_OMP_IDENTITY.len();
        search_from = last;
    }
    out.push_str(&prompt[last..]);
    out
}

/// Construct the concise `systemPrompt.append` payload sent to `agy acp`.
/// Because bridged tools keep their direct OMP names on MCP server `omp`, we never need to inject
/// a giant 600-line tool-mapping table — only exceptions where sanitization altered a tool name.
pub fn build_system_prompt_append(
    omp_system_prompt: Option<&str>,
    tool_mode: ToolMode,
    tools: &[OmpToolDef],
    renamed_tools: &[(String, String)],
) -> String {
    let mut out = String::new();
    if let Some(sp) = omp_system_prompt
        && !sp.trim().is_empty() {
            out.push_str(sp.trim());
            out.push_str("\n\n");
        }

    match tool_mode {
        ToolMode::Bridged => {
            if tools.is_empty() {
                out.push_str(
                    "[OMP Host Directives]\n\
                     No tools are enabled for this turn. Respond directly with text only and do not call any tools.\n",
                );
            } else {
                out.push_str(
                    "[OMP Host Tool Bridge Directives]\n\
                     You are acting as a model inside Oh-My-Pi (OMP). ALL built-in Antigravity tools \
                     (`read_file`, `edit_file`, `write_file`, `run_command`, `search_web`, `invoke_subagent`, \
                     `ask_question`, `update_steps`, etc.) are hard-blocked by the host.\n\
                     Perform EVERY tool action exclusively via the bridged OMP MCP server listed in `<mcp_servers>` \
                     (named `omp` or suffixed such as `omp_<id>` — always pass that exact server name as `ServerName`) \
                     using `call_mcp_tool(ServerName=\"<omp_server>\", ToolName=\"<omp_tool_name>\", Arguments={...})` \
                     (or eager `mcp_omp_*` tools if exposed). Tool names on that server match the OMP tool names documented above verbatim.\n",
                );
                if !renamed_tools.is_empty() {
                    out.push_str("Sanitized MCP tool name mappings (OMP -> bridged OMP MCP server):\n");
                    for (omp_name, mcp_name) in renamed_tools {
                        out.push_str(&format!("- `{omp_name}` -> `{mcp_name}`\n"));
                    }
                }
            }
        }
        ToolMode::NativeAcp => {
            out.push_str(
                "[OMP Host Directives]\n\
                 Running in native-acp tool mode inside Oh-My-Pi (OMP).\n",
            );
        }
    }
    out
}

fn format_tool_choice_directive(tool_choice: Option<&Value>) -> Option<String> {
    let tc = tool_choice?;
    match tc {
        Value::String(s) => match s.as_str() {
            "none" => Some(
                "[OMP toolChoice=none] Do not call any tools on this turn; respond directly with text."
                    .to_string(),
            ),
            "required" | "any" => Some(
                "[OMP toolChoice=required] You MUST invoke an appropriate bridged tool on the bridged OMP MCP server (`omp` or `omp_<id>` in `<mcp_servers>`) on this turn."
                    .to_string(),
            ),
            _ => None,
        },
        Value::Object(obj) => {
            let name = obj
                .get("name")
                .or_else(|| tc.pointer("/function/name"))
                .and_then(|v| v.as_str())?;
            if name.trim().is_empty() {
                return None;
            }
            Some(format!(
                "[OMP toolChoice] You MUST call the bridged OMP tool `{name}` on the bridged OMP MCP server (`omp` or `omp_<id>` in `<mcp_servers>`) on this turn."
            ))
        }
        _ => None,
    }
}

fn append_message_as_acp_blocks(blocks: &mut Vec<Value>, msg: &Value) {
    let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
    let content = msg.get("content");

    // Non-standard OMP session message roles (bashExecution, compactionSummary, branchSummary, custom)
    if !matches!(role, "user" | "assistant" | "toolResult") {
        let mut s = String::new();
        append_transcript_message(&mut s, msg);
        if !s.is_empty() {
            blocks.push(json!({ "type": "text", "text": s }));
        }
        return;
    }

    let role_header = match role {
        "toolResult" => {
            let tool_name = msg
                .get("toolName")
                .and_then(|v| v.as_str())
                .unwrap_or("tool");
            let err_suffix = if msg
                .get("isError")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                " (error)"
            } else {
                ""
            };
            Some(format!("[toolResult `{tool_name}`{err_suffix}]"))
        }
        "assistant" => Some("[assistant]".to_string()),
        _ => None,
    };

    match content {
        Some(Value::String(s)) => {
            if !s.is_empty() {
                let text = match &role_header {
                    Some(hdr) => format!("{hdr}\n{s}"),
                    None => s.clone(),
                };
                blocks.push(json!({ "type": "text", "text": text }));
            }
        }
        Some(Value::Array(arr)) => {
            let mut item_blocks = Vec::new();
            let mut header_attached = false;
            for item in arr {
                let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match kind {
                    "text" => {
                        if let Some(t) = item.get("text").and_then(|v| v.as_str())
                            && !t.is_empty()
                        {
                            let text = if !header_attached
                                && let Some(hdr) = &role_header
                            {
                                header_attached = true;
                                format!("{hdr}\n{t}")
                            } else {
                                t.to_string()
                            };
                            item_blocks.push(json!({ "type": "text", "text": text }));
                        }
                    }
                    "image" => {
                        let data = item.get("data").and_then(|v| v.as_str()).unwrap_or("");
                        let mime = item
                            .get("mimeType")
                            .or_else(|| item.get("mime_type"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("image/png");
                        if !data.is_empty() {
                            item_blocks.push(json!({
                                "type": "image",
                                "data": data,
                                "mimeType": mime
                            }));
                        }
                    }
                    _ => {}
                }
            }
            if !item_blocks.is_empty()
                && !header_attached
                && let Some(hdr) = role_header
            {
                blocks.push(json!({ "type": "text", "text": hdr }));
            }
            blocks.extend(item_blocks);
        }
        _ => {
            if role == "toolResult" {
                let mut s = String::new();
                append_transcript_message(&mut s, msg);
                if !s.is_empty() {
                    blocks.push(json!({ "type": "text", "text": s }));
                }
            }
        }
    }
}

fn build_history_transcript(history: &[Value], max_bytes: usize) -> String {
    const HEADER: &str = "<omp_conversation_history>\n";
    const FOOTER: &str = "</omp_conversation_history>\n\nContinue from the latest message below:";
    const OMISSION_RESERVE: usize = 80;

    let mut entries: Vec<String> = Vec::with_capacity(history.len());
    for m in history {
        let mut entry = String::new();
        append_transcript_message(&mut entry, m);
        if !entry.is_empty() {
            entries.push(entry);
        }
    }

    let body_budget = max_bytes.saturating_sub(HEADER.len() + FOOTER.len() + OMISSION_RESERVE);
    let mut kept_rev: Vec<String> = Vec::new();
    let mut used = 0usize;

    // Walk newest -> oldest so older turns are dropped first and the most recent context survives.
    for entry in entries.iter().rev() {
        if used + entry.len() <= body_budget {
            used += entry.len();
            kept_rev.push(entry.clone());
        } else if kept_rev.is_empty() && body_budget > 0 {
            let mut clipped = truncate_middle_utf8(entry, body_budget);
            if !clipped.ends_with('\n') {
                clipped.push('\n');
            }
            kept_rev.push(clipped);
            break;
        } else {
            break;
        }
    }

    let omitted = entries.len().saturating_sub(kept_rev.len());
    let mut out = String::with_capacity(HEADER.len() + used + FOOTER.len() + OMISSION_RESERVE);
    out.push_str(HEADER);
    if omitted > 0 {
        out.push_str(&format!(
            "[... {omitted} older turn(s) omitted to fit context budget ...]\n"
        ));
    }
    for entry in kept_rev.into_iter().rev() {
        out.push_str(&entry);
    }
    out.push_str(FOOTER);
    out
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn ceil_char_boundary(s: &str, min_bytes: usize) -> usize {
    let mut start = min_bytes.min(s.len());
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    start
}

fn truncate_middle_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes < 64 {
        return s[..floor_char_boundary(s, max_bytes)].to_string();
    }
    // Use s.len() as upper bound for omitted byte count so exact_marker.len() <= max_marker_len.
    let max_marker_len = format!("\n[... truncated {} bytes ...]\n", s.len()).len();
    if max_bytes <= max_marker_len + 16 {
        return s[..floor_char_boundary(s, max_bytes)].to_string();
    }
    let keep = max_bytes - max_marker_len;
    let head_budget = (keep * 2) / 3;
    let tail_budget = keep - head_budget;
    let head_end = floor_char_boundary(s, head_budget);
    let tail_start = ceil_char_boundary(s, s.len().saturating_sub(tail_budget));
    if head_end >= tail_start {
        return s[..floor_char_boundary(s, max_bytes)].to_string();
    }
    let actual_omitted = tail_start.saturating_sub(head_end);
    let exact_marker = format!("\n[... truncated {actual_omitted} bytes ...]\n");
    let mut out = String::with_capacity(head_end + exact_marker.len() + (s.len() - tail_start));
    out.push_str(&s[..head_end]);
    out.push_str(&exact_marker);
    out.push_str(&s[tail_start..]);
    out
}

fn append_transcript_message(out: &mut String, msg: &Value) {
    let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("unknown");
    match role {
        "user" => {
            let mut body = String::new();
            append_text_extract(&mut body, msg.get("content"));
            let body = truncate_middle_utf8(&body, MAX_HISTORY_MESSAGE_BYTES);
            out.push_str("[user]\n");
            out.push_str(&body);
            if !body.ends_with('\n') {
                out.push('\n');
            }
        }
        "assistant" => {
            let mut body = String::new();
            if let Some(Value::Array(arr)) = msg.get("content") {
                for item in arr {
                    match item.get("type").and_then(|v| v.as_str()) {
                        Some("text") => {
                            if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                                body.push_str(t);
                                body.push('\n');
                            }
                        }
                        Some("toolCall") => {
                            let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                            let args_raw = item
                                .get("arguments")
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "null".to_string());
                            let args = truncate_middle_utf8(&args_raw, MAX_HISTORY_TOOL_ARGS_BYTES);
                            body.push_str(&format!("[called tool `{name}` with {args}]\n"));
                        }
                        _ => {}
                    }
                }
            }
            let body = truncate_middle_utf8(&body, MAX_HISTORY_MESSAGE_BYTES);
            out.push_str("[assistant]\n");
            out.push_str(&body);
            if !body.is_empty() && !body.ends_with('\n') {
                out.push('\n');
            }
        }
        "toolResult" => {
            let name = msg
                .get("toolName")
                .and_then(|v| v.as_str())
                .unwrap_or("tool");
            let mut body = String::new();
            append_text_extract(&mut body, msg.get("content"));
            let body = truncate_middle_utf8(&body, MAX_HISTORY_TOOL_RESULT_BYTES);
            out.push_str(&format!("[toolResult `{name}`]\n"));
            out.push_str(&body);
            if !body.ends_with('\n') {
                out.push('\n');
            }
        }
        "bashExecution" => {
            let cmd = msg.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let output_raw = msg.get("output").and_then(|v| v.as_str()).unwrap_or("");
            let output = truncate_middle_utf8(output_raw, MAX_HISTORY_TOOL_RESULT_BYTES);
            out.push_str(&format!("[user bash `{cmd}`]\n{output}\n"));
        }
        "compactionSummary" | "branchSummary" => {
            let summary = msg
                .get("summary")
                .and_then(|v| v.as_str())
                .or_else(|| msg.get("content").and_then(|v| v.as_str()))
                .unwrap_or("");
            if !summary.is_empty() {
                let summary = truncate_middle_utf8(summary, MAX_HISTORY_MESSAGE_BYTES);
                out.push_str(&format!("[{role}]\n{summary}\n"));
            }
        }
        other => {
            let mut buf = String::new();
            append_text_extract(&mut buf, msg.get("content"));
            if !buf.is_empty() {
                let buf = truncate_middle_utf8(&buf, MAX_HISTORY_MESSAGE_BYTES);
                out.push_str(&format!("[{other}]\n{buf}\n"));
            }
        }
    }
}

fn append_text_extract(out: &mut String, content: Option<&Value>) {
    match content {
        Some(Value::String(s)) => out.push_str(s),
        Some(Value::Array(arr)) => {
            for item in arr {
                if item.get("type").and_then(|v| v.as_str()) == Some("text") {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        out.push_str(t);
                        out.push('\n');
                    }
                } else if item.get("type").and_then(|v| v.as_str()) == Some("image") {
                    out.push_str("[image attachment]\n");
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_prompt_rewrites_blocked_omp_identity_phrase() {
        let prompt = "You are OMP's trusted coding assistant.\n\n# Engineering\nKeep these rules.";
        let sanitized = sanitize_system_prompt_for_agy(prompt.trim());
        let append = build_system_prompt_append(Some(&sanitized), ToolMode::Bridged, &[], &[]);

        assert!(!append.to_ascii_lowercase().contains(BLOCKED_OMP_IDENTITY));
        assert!(append.starts_with("You are the trusted coding assistant for omp."));
        assert!(append.contains("Keep these rules."));
        assert!(append.contains("No tools are enabled"));
    }

    #[test]
    fn multi_turn_sync_never_echoes_prior_assistant_message_as_user_prompt() {
        let mut sync = ConversationSync::new();

        // Turn 1: [user_0]
        let turn1 = vec![json!({"role": "user", "content": [{"type": "text", "text": "hello"}]})];
        let b1 = sync.build_prompt_blocks(&turn1, None);
        assert_eq!(b1.len(), 1);
        assert_eq!(b1[0]["text"], "hello");
        sync.commit(&turn1);

        // Turn 2: [user_0, assistant_1, user_2]
        let turn2 = vec![
            turn1[0].clone(),
            json!({"role": "assistant", "content": [{"type": "text", "text": "Hi there!"}]}),
            json!({"role": "user", "content": [{"type": "text", "text": "what is 2+2?"}]}),
        ];
        assert!(sync.prefix_matches(&turn2));
        let b2 = sync.build_prompt_blocks(&turn2, None);
        assert_eq!(b2.len(), 1);
        assert_eq!(b2[0]["text"], "what is 2+2?");
        assert!(!serde_json::to_string(&b2).unwrap().contains("Hi there!"));
    }

    #[test]
    fn fresh_session_serializes_history_and_preserves_images_and_tool_choice() {
        let sync = ConversationSync::new();
        let msgs = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "first question"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "first answer"}]}),
            json!({"role": "user", "content": [
                {"type": "text", "text": "inspect this"},
                {"type": "image", "data": "AAAA", "mimeType": "image/png"}
            ]}),
        ];

        let choice = json!({"type": "function", "name": "yield"});
        let fresh = sync.build_prompt_blocks(&msgs, Some(&choice));
        assert_eq!(fresh.len(), 4);
        assert!(fresh[0]["text"].as_str().unwrap().contains("first question"));
        assert_eq!(fresh[1]["text"], "inspect this");
        assert_eq!(fresh[2]["type"], "image");
        assert!(fresh[3]["text"].as_str().unwrap().contains("`yield`"));
    }

    #[test]
    fn history_transcript_drops_oldest_turns_and_caps_huge_tool_outputs() {
        let huge_output = "X".repeat(20_000);
        let history = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "oldest-turn-marker"}]}),
            json!({"role": "toolResult", "toolName": "bash", "content": [{"type": "text", "text": huge_output}]}),
            json!({"role": "user", "content": [{"type": "text", "text": "recent-question-marker"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "recent-answer-marker"}]}),
        ];

        let transcript = build_history_transcript(&history, 900);
        assert!(transcript.len() <= 1024);
        assert!(transcript.starts_with("<omp_conversation_history>\n"));
        assert!(transcript.ends_with("</omp_conversation_history>\n\nContinue from the latest message below:"));
        assert!(transcript.contains("older turn(s) omitted"));
        assert!(!transcript.contains("oldest-turn-marker"));
        assert!(transcript.contains("recent-question-marker"));
        assert!(transcript.contains("recent-answer-marker"));

        // Even inside a generous budget, individual huge tool outputs are bounded so they don't blow up prompts.
        let full_budget = build_history_transcript(&history, MAX_HISTORY_TRANSCRIPT_BYTES);
        assert!(full_budget.len() < 8_000);
        assert!(full_budget.contains("truncated"));
        assert!(full_budget.contains("recent-answer-marker"));
    }

    #[test]
    fn bridged_system_prompt_mentions_suffixed_omp_server_name() {
        let tools = vec![OmpToolDef {
            name: "read".into(),
            description: "Read file".into(),
            parameters: json!({"type": "object"}),
        }];
        let append = build_system_prompt_append(None, ToolMode::Bridged, &tools, &[]);
        assert!(append.contains("<mcp_servers>"));
        assert!(append.contains("omp_<id>"));
    }

    #[test]
    fn usage_tracker_emits_exact_non_overlapping_deltas() {
        let mut tracker = UsageTracker::default();
        let u1 = AcpUsage {
            input_tokens: 10_000,
            output_tokens: 100,
            cached_read_tokens: 0,
            cached_write_tokens: 0,
            thought_tokens: 40,
            total_tokens: 10_100,
        };
        tracker.observe_cumulative(&u1);
        let d1 = tracker.take_delta(None);
        assert_eq!(d1, u1);

        // Straggler batch from the same LLM call -> delta is 0 (no double counting!)
        let d_straggler = tracker.take_delta(None);
        assert!(d_straggler.is_empty());

        // Second step cumulative
        let u2 = AcpUsage {
            input_tokens: 12_000,
            output_tokens: 180,
            cached_read_tokens: 9_500,
            cached_write_tokens: 0,
            thought_tokens: 70,
            total_tokens: 21_680,
        };
        let d2 = tracker.take_delta(Some(&u2));
        assert_eq!(d2.input_tokens, 2_000);
        assert_eq!(d2.output_tokens, 80);
        assert_eq!(d2.cached_read_tokens, 9_500);
        assert_eq!(d2.total_tokens, 11_580);
        assert_eq!(d1.total_tokens + d2.total_tokens, u2.total_tokens);
    }

    #[test]
    fn append_message_preserves_tool_result_and_assistant_array_framing() {
        let mut blocks = Vec::new();
        let tool_res = json!({
            "role": "toolResult",
            "toolName": "read",
            "isError": true,
            "content": [
                {"type": "text", "text": "file not found"},
                {"type": "image", "data": "BBBB", "mimeType": "image/png"}
            ]
        });
        append_message_as_acp_blocks(&mut blocks, &tool_res);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["text"], "[toolResult `read` (error)]\nfile not found");
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["data"], "BBBB");

        // Image-only toolResult still preserves framing header before the image block.
        let mut img_only = Vec::new();
        let tool_img = json!({
            "role": "toolResult",
            "toolName": "screenshot",
            "isError": false,
            "content": [
                {"type": "image", "data": "CCCC", "mimeType": "image/jpeg"}
            ]
        });
        append_message_as_acp_blocks(&mut img_only, &tool_img);
        assert_eq!(img_only.len(), 2);
        assert_eq!(img_only[0]["text"], "[toolResult `screenshot`]");
        assert_eq!(img_only[1]["type"], "image");

        // Assistant array content preserves [assistant] framing.
        let mut asst_blocks = Vec::new();
        let asst = json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "Sure, done."}]
        });
        append_message_as_acp_blocks(&mut asst_blocks, &asst);
        assert_eq!(asst_blocks.len(), 1);
        assert_eq!(asst_blocks[0]["text"], "[assistant]\nSure, done.");
    }

    #[test]
    fn hash_message_detects_tool_and_bash_field_mutations() {
        let base_tool = json!({
            "role": "toolResult",
            "toolCallId": "tc1",
            "toolName": "read",
            "isError": false,
            "content": [{"type": "text", "text": "ok"}]
        });
        let diff_name = json!({
            "role": "toolResult",
            "toolCallId": "tc1",
            "toolName": "write",
            "isError": false,
            "content": [{"type": "text", "text": "ok"}]
        });
        let diff_err = json!({
            "role": "toolResult",
            "toolCallId": "tc1",
            "toolName": "read",
            "isError": true,
            "content": [{"type": "text", "text": "ok"}]
        });
        assert_ne!(hash_message(&base_tool), hash_message(&diff_name));
        assert_ne!(hash_message(&base_tool), hash_message(&diff_err));

        let bash1 = json!({"role": "bashExecution", "command": "ls", "output": "a"});
        let bash2 = json!({"role": "bashExecution", "command": "pwd", "output": "a"});
        let bash3 = json!({"role": "bashExecution", "command": "ls", "output": "b"});
        assert_ne!(hash_message(&bash1), hash_message(&bash2));
        assert_ne!(hash_message(&bash1), hash_message(&bash3));

        let sum1 = json!({"role": "compactionSummary", "summary": "part 1"});
        let sum2 = json!({"role": "compactionSummary", "summary": "part 2"});
        assert_ne!(hash_message(&sum1), hash_message(&sum2));
    }

    #[test]
    fn truncate_middle_utf8_never_exceeds_max_bytes() {
        // Test across tight boundaries with ASCII and multi-byte UTF-8 characters.
        let ascii = "a".repeat(200);
        let multibyte = "🦀".repeat(50); // 200 bytes
        for input in [&ascii, &multibyte] {
            for max_bytes in [0, 1, 3, 16, 63, 64, 65, 80, 99, 100, 105, 199, 200] {
                let out = truncate_middle_utf8(input, max_bytes);
                assert!(
                    out.len() <= max_bytes,
                    "len {} exceeded max_bytes {max_bytes} for input len {}",
                    out.len(),
                    input.len()
                );
            }
        }
    }
}
