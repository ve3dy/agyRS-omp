use crate::acp::protocol::AcpUsage;
use crate::config::ToolMode;
use crate::mcp::bridge::{OmpToolDef, hash_json_value};
use serde_json::{Value, json};
use std::borrow::Cow;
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

/// Structural fingerprint of an already-synced OMP message.
///
/// Designed to distinguish non-destructive in-place OMP maintenance on historical turns
/// (provider image limit pruning, Spotlight `toolResult` trimming, assistant `thinking` stripping)
/// from genuine conversation divergence (rewind, branch, compaction, edited user prompts, or
/// replaced images/tool calls), so warm ACP KV caches are preserved across long sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SyncedMessage {
    role: String,
    /// Structural identity hash:
    /// - `toolResult` (with `toolCallId`): `(role, toolCallId, toolName, isError)`
    /// - `toolResult` (without `toolCallId`): `(role, toolName, isError)`
    /// - `user` / other: `(role, normalized_non_omission_text)`
    /// - `assistant`: `(role, visible_text + toolCalls)` (ignores `thinking` / telemetry)
    /// - `bashExecution`: `(role, command)`
    /// - `compactionSummary` / `branchSummary`: `(role, summary + content)`
    identity_hash: u64,
    /// Secondary body hash used for `bashExecution` output and `toolResult` without `toolCallId`.
    body_hash: u64,
    /// Ordered hashes of `{type: "image"}` blocks originally present in this message.
    /// Empty for text-only messages (zero heap allocation).
    image_hashes: Vec<u64>,
    has_tool_call_id: bool,
}

impl SyncedMessage {
    fn from_value(m: &Value) -> Self {
        let role = m
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let image_hashes = extract_image_hashes(m.get("content"));
        let mut id_h = DefaultHasher::new();
        "role".hash(&mut id_h);
        role.hash(&mut id_h);

        let mut body_hash = 0u64;
        let mut has_tool_call_id = false;

        match role.as_str() {
            "toolResult" => {
                if let Some(tc_id) = m
                    .get("toolCallId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    has_tool_call_id = true;
                    "toolCallId".hash(&mut id_h);
                    tc_id.hash(&mut id_h);
                }
                if let Some(tool_name) = m.get("toolName").and_then(|v| v.as_str()) {
                    "toolName".hash(&mut id_h);
                    tool_name.hash(&mut id_h);
                }
                if let Some(is_error) = m.get("isError").and_then(|v| v.as_bool()) {
                    "isError".hash(&mut id_h);
                    is_error.hash(&mut id_h);
                }
                if !has_tool_call_id {
                    body_hash = hash_normalized_text_content(m.get("content"));
                }
            }
            "assistant" => {
                hash_assistant_visible_content(m.get("content"), &mut id_h);
            }
            "bashExecution" => {
                if let Some(command) = m.get("command").and_then(|v| v.as_str()) {
                    "command".hash(&mut id_h);
                    command.hash(&mut id_h);
                }
                body_hash = hash_str(m.get("output").and_then(|v| v.as_str()).unwrap_or(""));
            }
            "compactionSummary" | "branchSummary" => {
                if let Some(summary) = m.get("summary").and_then(|v| v.as_str()) {
                    "summary".hash(&mut id_h);
                    summary.hash(&mut id_h);
                }
                if let Some(content) = m.get("content") {
                    "content".hash(&mut id_h);
                    hash_json_value(content, &mut id_h);
                }
            }
            _ => {
                // "user" and any other roles: hash text after stripping OMP image-omission markers.
                let text_hash = hash_normalized_text_content(m.get("content"));
                "text".hash(&mut id_h);
                text_hash.hash(&mut id_h);
            }
        }

        Self {
            role,
            identity_hash: id_h.finish(),
            body_hash,
            image_hashes,
            has_tool_call_id,
        }
    }

    fn matches(&self, incoming: &Value) -> bool {
        let cur = Self::from_value(incoming);
        if self.role != cur.role || self.identity_hash != cur.identity_hash {
            return false;
        }
        // Any remaining images in the historical message must be a subsequence of the originally
        // synced images (omitting older images for provider limits is allowed; replacing an image
        // with a different image is treated as divergence).
        if !is_u64_subsequence(&cur.image_hashes, &self.image_hashes) {
            return false;
        }
        match self.role.as_str() {
            "toolResult" if !self.has_tool_call_id => {
                self.body_hash == cur.body_hash
                    || content_has_omp_pruning_marker(incoming.get("content"))
            }
            "bashExecution" => {
                self.body_hash == cur.body_hash
                    || incoming
                        .get("output")
                        .and_then(|v| v.as_str())
                        .is_some_and(str_has_omp_pruning_marker)
            }
            _ => true,
        }
    }
}

/// Pure, incremental conversation synchronization tracker between OMP's full `context.messages`
/// array and an incremental ACP session trajectory.
#[derive(Debug, Clone, Default)]
pub struct ConversationSync {
    synced: Vec<SyncedMessage>,
}

impl ConversationSync {
    pub fn new() -> Self {
        Self { synced: Vec::new() }
    }

    pub fn synced_len(&self) -> usize {
        self.synced.len()
    }

    /// Verify that `messages[..synced_len]` matches what was previously synced to this ACP session.
    /// Tolerates non-destructive in-place OMP pruning (image-limit omissions, Spotlight `toolResult`
    /// trimming, assistant `thinking` stripping) while rejecting rewinds, branches, compactions,
    /// and edited user prompts.
    pub fn prefix_matches(&self, messages: &[Value]) -> bool {
        if self.synced.len() > messages.len() {
            return false;
        }
        for (expected, msg) in self.synced.iter().zip(messages.iter()) {
            if !expected.matches(msg) {
                return false;
            }
        }
        true
    }

    /// Record all messages up to `messages.len()` as synced.
    /// Preserves existing fingerprints for already-synced indices so original image hashes remain
    /// authoritative even after OMP later prunes images from those historical turns.
    pub fn commit(&mut self, messages: &[Value]) {
        let start = self.synced.len().min(messages.len());
        if start < self.synced.len() {
            self.synced.truncate(start);
        }
        for msg in &messages[start..] {
            self.synced.push(SyncedMessage::from_value(msg));
        }
    }

    /// Slice of messages not yet synced to the ACP session.
    pub fn unsynced<'a>(&self, messages: &'a [Value]) -> &'a [Value] {
        let n = self.synced.len();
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

        if self.synced.is_empty() && unsynced.len() > 1 {
            let transcript = build_history_transcript(
                &unsynced[..unsynced.len() - 1],
                MAX_HISTORY_TRANSCRIPT_BYTES,
            );
            blocks.push(json!({ "type": "text", "text": transcript }));
            if let Some(last) = unsynced.last() {
                append_message_as_acp_blocks(&mut blocks, last);
            }
        } else if !self.synced.is_empty() {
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

fn is_u64_subsequence(needle: &[u64], haystack: &[u64]) -> bool {
    if needle.len() > haystack.len() {
        return false;
    }
    let mut hi = 0usize;
    for &n in needle {
        let mut found = false;
        while hi < haystack.len() {
            let cur = haystack[hi];
            hi += 1;
            if cur == n {
                found = true;
                break;
            }
        }
        if !found {
            return false;
        }
    }
    true
}

fn extract_image_hashes(content: Option<&Value>) -> Vec<u64> {
    let Some(Value::Array(arr)) = content else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if item.get("type").and_then(|v| v.as_str()) == Some("image") {
            let mut h = DefaultHasher::new();
            if let Some(data) = item.get("data").and_then(|v| v.as_str()) {
                data.hash(&mut h);
            }
            if let Some(mime) = item
                .get("mimeType")
                .or_else(|| item.get("mime_type"))
                .and_then(|v| v.as_str())
            {
                mime.hash(&mut h);
            }
            out.push(h.finish());
        }
    }
    out
}

/// Returns true if `inside` (the text strictly inside `[...]`) is an OMP image-omission marker
/// such as `1 image omitted: provider image limit`, `4 images omitted: ...`, or `image omitted`.
fn is_image_omission_bracket_body(inside: &str) -> bool {
    let rest = inside.trim_start();
    let rest = rest
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .trim_start();
    let lower = rest.as_bytes();
    let matches_prefix = |prefix: &[u8]| {
        lower.len() >= prefix.len()
            && lower[..prefix.len()].eq_ignore_ascii_case(prefix)
            && (lower.len() == prefix.len()
                || matches!(lower[prefix.len()], b':' | b' ' | b'\t' | b'-' | b'('))
    };
    matches_prefix(b"image omitted") || matches_prefix(b"images omitted")
}

/// Strip OMP `[N image(s) omitted: ...]` placeholders without allocating on the common path
/// where no such marker is present.
fn strip_image_omission_markers(s: &str) -> Cow<'_, str> {
    if !s.contains('[') {
        return Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    let mut out: Option<String> = None;
    let mut last_copied = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'['
            && let Some(rel_end) = s[i + 1..].find(']')
        {
            let close = i + 1 + rel_end;
            let inside = &s[i + 1..close];
            if !inside.contains('\n') && is_image_omission_bracket_body(inside) {
                let buf = out.get_or_insert_with(|| String::with_capacity(s.len()));
                let mut copy_end = i;
                // Trim a single newline immediately preceding a standalone marker.
                if copy_end > last_copied && bytes[copy_end - 1] == b'\n' {
                    copy_end -= 1;
                }
                buf.push_str(&s[last_copied..copy_end]);
                last_copied = close + 1;
                i = last_copied;
                continue;
            }
        }
        i += 1;
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&s[last_copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(s),
    }
}

fn str_has_omp_pruning_marker(s: &str) -> bool {
    s.contains("[cut: local://")
        || s.contains("[display only: compacted/trimmed")
        || s.contains("lines: read local://")
}

fn content_has_omp_pruning_marker(content: Option<&Value>) -> bool {
    match content {
        Some(Value::String(s)) => str_has_omp_pruning_marker(s),
        Some(Value::Array(arr)) => arr.iter().any(|item| {
            item.get("type").and_then(|v| v.as_str()) == Some("text")
                && item
                    .get("text")
                    .and_then(|v| v.as_str())
                    .is_some_and(str_has_omp_pruning_marker)
        }),
        _ => false,
    }
}

fn hash_normalized_text_content(content: Option<&Value>) -> u64 {
    let mut h = DefaultHasher::new();
    match content {
        Some(Value::String(s)) => {
            let cleaned = strip_image_omission_markers(s);
            let trimmed = cleaned.trim();
            if !trimmed.is_empty() {
                "t".hash(&mut h);
                trimmed.hash(&mut h);
            }
        }
        Some(Value::Array(arr)) => {
            for item in arr {
                let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match kind {
                    "text" => {
                        if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                            let cleaned = strip_image_omission_markers(t);
                            let trimmed = cleaned.trim();
                            if !trimmed.is_empty() {
                                "t".hash(&mut h);
                                trimmed.hash(&mut h);
                            }
                        }
                    }
                    "image" => {}
                    _ => {
                        "other".hash(&mut h);
                        hash_json_value(item, &mut h);
                    }
                }
            }
        }
        Some(other) if !other.is_null() => {
            "raw".hash(&mut h);
            hash_json_value(other, &mut h);
        }
        _ => {}
    }
    h.finish()
}

fn hash_assistant_visible_content(content: Option<&Value>, h: &mut impl Hasher) {
    match content {
        Some(Value::String(s)) => {
            "text".hash(h);
            s.hash(h);
        }
        Some(Value::Array(arr)) => {
            for item in arr {
                match item.get("type").and_then(|v| v.as_str()) {
                    Some("text") => {
                        if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                            "text".hash(h);
                            t.hash(h);
                        }
                    }
                    Some("toolCall") => {
                        "toolCall".hash(h);
                        item.get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .hash(h);
                        item.get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .hash(h);
                        if let Some(args) = item.get("arguments") {
                            hash_json_value(args, h);
                        }
                    }
                    // Ignore thinking / redacted_thinking blocks so stripping old thoughts
                    // never forces an unnecessary ACP session reset.
                    Some("thinking" | "redacted_thinking") => {}
                    _ => {
                        "other".hash(h);
                        hash_json_value(item, h);
                    }
                }
            }
        }
        Some(other) if !other.is_null() => hash_json_value(other, h),
        _ => {}
    }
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
    fn prefix_matches_detects_tool_bash_and_summary_field_mutations() {
        let mut tool_sync = ConversationSync::new();
        let base_tool = json!({
            "role": "toolResult",
            "toolCallId": "tc1",
            "toolName": "read",
            "isError": false,
            "content": [{"type": "text", "text": "ok"}]
        });
        tool_sync.commit(std::slice::from_ref(&base_tool));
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
        assert!(!tool_sync.prefix_matches(&[diff_name]));
        assert!(!tool_sync.prefix_matches(&[diff_err]));

        let mut bash_sync = ConversationSync::new();
        let bash1 = json!({"role": "bashExecution", "command": "ls", "output": "a"});
        bash_sync.commit(std::slice::from_ref(&bash1));
        let bash2 = json!({"role": "bashExecution", "command": "pwd", "output": "a"});
        let bash3 = json!({"role": "bashExecution", "command": "ls", "output": "b"});
        let bash_trimmed = json!({"role": "bashExecution", "command": "ls", "output": "a\n[cut: local://1.log]"});
        assert!(!bash_sync.prefix_matches(&[bash2]));
        assert!(!bash_sync.prefix_matches(&[bash3]));
        assert!(bash_sync.prefix_matches(&[bash_trimmed]));

        let mut sum_sync = ConversationSync::new();
        let sum1 = json!({"role": "compactionSummary", "summary": "part 1"});
        let sum2 = json!({"role": "compactionSummary", "summary": "part 2"});
        sum_sync.commit(&[sum1]);
        assert!(!sum_sync.prefix_matches(&[sum2]));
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

    #[test]
    fn prefix_matches_tolerates_omp_image_omission_and_spotlight_trimming() {
        let mut sync = ConversationSync::new();

        let turn1 = vec![
            json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "inspect screenshots"},
                    {"type": "image", "data": "USER_IMG_1", "mimeType": "image/webp"}
                ]
            }),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "deep internal thought"},
                    {"type": "toolCall", "id": "tc_eval", "name": "eval", "arguments": {"code": "shot()"}}
                ]
            }),
            json!({
                "role": "toolResult",
                "toolCallId": "tc_eval",
                "toolName": "eval",
                "isError": false,
                "content": [
                    {"type": "text", "text": "Captured 4 views\nlong output here"},
                    {"type": "image", "data": "IMG_A", "mimeType": "image/png"},
                    {"type": "image", "data": "IMG_B", "mimeType": "image/png"},
                    {"type": "image", "data": "IMG_C", "mimeType": "image/png"},
                    {"type": "image", "data": "IMG_D", "mimeType": "image/png"}
                ]
            }),
        ];
        sync.commit(&turn1);

        // Turn 2: OMP omits user image, strips assistant thinking, trims toolResult via Spotlight,
        // and omits 2 of 4 toolResult images due to provider image limit.
        let turn2_pruned = vec![
            json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "inspect screenshots"},
                    {"type": "text", "text": "[1 image omitted: provider image limit]"}
                ]
            }),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "toolCall", "id": "tc_eval", "name": "eval", "arguments": {"code": "shot()"}}
                ]
            }),
            json!({
                "role": "toolResult",
                "toolCallId": "tc_eval",
                "toolName": "eval",
                "isError": false,
                "content": [
                    {"type": "text", "text": "[display only: compacted/trimmed; verbatim: local://109.log]\nCaptured 4 views\n[cut: local://109.log]"},
                    {"type": "image", "data": "IMG_A", "mimeType": "image/png"},
                    {"type": "image", "data": "IMG_B", "mimeType": "image/png"},
                    {"type": "text", "text": "[2 images omitted: provider image limit]"}
                ]
            }),
            json!({
                "role": "user",
                "content": [{"type": "text", "text": "next step"}]
            }),
        ];
        assert!(sync.prefix_matches(&turn2_pruned));
        assert_eq!(sync.unsynced(&turn2_pruned).len(), 1);

        // Turn 3: OMP omits the remaining 2 images as well (inline marker concatenated to text).
        let mut turn3 = turn2_pruned.clone();
        turn3[2]["content"] = json!([
            {"type": "text", "text": "[cut: local://109.log][4 images omitted: provider image limit]"}
        ]);
        assert!(sync.prefix_matches(&turn3));
    }

    #[test]
    fn prefix_matches_rejects_true_divergence_rewind_compaction_and_edits() {
        let mut sync = ConversationSync::new();
        let base = vec![
            json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "original prompt"},
                    {"type": "image", "data": "IMG_ORIG", "mimeType": "image/png"}
                ]
            }),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "original reply"},
                    {"type": "toolCall", "id": "tc_1", "name": "read", "arguments": {"path": "a.rs"}}
                ]
            }),
            json!({
                "role": "toolResult",
                "toolCallId": "tc_1",
                "toolName": "read",
                "isError": false,
                "content": [{"type": "text", "text": "file contents"}]
            }),
        ];
        sync.commit(&base);

        // 1. Rewind / shorter history
        assert!(!sync.prefix_matches(&base[..2]));

        // 2. Edited user prompt text
        let mut edited_user = base.clone();
        edited_user[0]["content"] = json!([{"type": "text", "text": "different prompt"}]);
        assert!(!sync.prefix_matches(&edited_user));

        // 3. Replaced user image with a *different* image (not merely omitted)
        let mut replaced_img = base.clone();
        replaced_img[0]["content"] = json!([
            {"type": "text", "text": "original prompt"},
            {"type": "image", "data": "IMG_DIFFERENT", "mimeType": "image/png"}
        ]);
        assert!(!sync.prefix_matches(&replaced_img));

        // 4. Branched assistant reply
        let mut diff_asst = base.clone();
        diff_asst[1]["content"] = json!([{"type": "text", "text": "different reply"}]);
        assert!(!sync.prefix_matches(&diff_asst));

        // 5. Compaction summary inserted at index 0
        let compacted = vec![
            json!({"role": "compactionSummary", "summary": "summary"}),
            base[1].clone(),
            base[2].clone(),
        ];
        assert!(!sync.prefix_matches(&compacted));

        // 6. toolResult identity changed (toolCallId, toolName, or isError)
        let mut diff_tc = base.clone();
        diff_tc[2]["toolCallId"] = json!("tc_other");
        assert!(!sync.prefix_matches(&diff_tc));

        let mut diff_err = base.clone();
        diff_err[2]["isError"] = json!(true);
        assert!(!sync.prefix_matches(&diff_err));
    }
}
