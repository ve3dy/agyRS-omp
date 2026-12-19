use crate::acp::protocol::AcpUsage;
use crate::mcp::bridge::hash_json_value;
use crate::prompt_format::{
    ContentPart, MAX_HISTORY_TRANSCRIPT_BYTES, append_message_as_acp_blocks,
    append_transcript_message, build_history_transcript, format_tool_choice_directive,
    iter_content_parts, tool_result_is_error,
};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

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

fn compute_message_hashes(role: &str, m: &Value) -> (u64, u64, bool) {
    let mut id_h = DefaultHasher::new();
    "role".hash(&mut id_h);
    role.hash(&mut id_h);

    let mut body_hash = 0u64;
    let mut has_tool_call_id = false;

    match role {
        "toolResult" => {
            if let Some(tc_id) = m
                .get("toolCallId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                has_tool_call_id = true;
                "toolCallId".hash(&mut id_h);
                tc_id.hash(&mut id_h);
            }
            if let Some(tool_name) = m.get("toolName").and_then(Value::as_str) {
                "toolName".hash(&mut id_h);
                tool_name.hash(&mut id_h);
            }
            let is_error = tool_result_is_error(m);
            "isError".hash(&mut id_h);
            is_error.hash(&mut id_h);
            if !has_tool_call_id {
                body_hash = hash_normalized_text_content(m.get("content"));
            }
        }
        "assistant" => {
            hash_assistant_visible_content(m.get("content"), &mut id_h);
        }
        "bashExecution" => {
            if let Some(command) = m.get("command").and_then(Value::as_str) {
                "command".hash(&mut id_h);
                command.hash(&mut id_h);
            }
            body_hash = hash_str(m.get("output").and_then(Value::as_str).unwrap_or(""));
        }
        "compactionSummary" | "branchSummary" => {
            if let Some(summary) = m.get("summary").and_then(Value::as_str) {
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

    (id_h.finish(), body_hash, has_tool_call_id)
}

impl SyncedMessage {
    fn from_value(m: &Value) -> Self {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        let (identity_hash, body_hash, has_tool_call_id) = compute_message_hashes(role, m);
        let image_hashes = extract_image_hashes(m.get("content"));

        Self {
            role: role.to_string(),
            identity_hash,
            body_hash,
            image_hashes,
            has_tool_call_id,
        }
    }

    fn matches(&self, incoming: &Value) -> bool {
        let incoming_role = incoming.get("role").and_then(Value::as_str).unwrap_or("");
        if self.role != incoming_role {
            return false;
        }
        let (identity_hash, body_hash, _) = compute_message_hashes(incoming_role, incoming);
        if self.identity_hash != identity_hash {
            return false;
        }
        // Any remaining images in the historical message must be a subsequence of the originally
        // synced images (omitting older images for provider limits is allowed; replacing an image
        // with a different image is treated as divergence).
        if !image_hashes_match_subsequence(incoming.get("content"), &self.image_hashes) {
            return false;
        }
        match self.role.as_str() {
            "toolResult" if !self.has_tool_call_id => {
                self.body_hash == body_hash
                    || content_has_omp_pruning_marker(incoming.get("content"))
            }
            "bashExecution" => {
                self.body_hash == body_hash
                    || incoming
                        .get("output")
                        .and_then(Value::as_str)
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
                let role = m.get("role").and_then(Value::as_str).unwrap_or("");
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

fn hash_image_part(data: &str, mime: &str) -> u64 {
    let mut h = DefaultHasher::new();
    b"img\0".hash(&mut h);
    data.hash(&mut h);
    b"\0mime\0".hash(&mut h);
    mime.hash(&mut h);
    h.finish()
}

fn extract_image_hashes(content: Option<&Value>) -> Vec<u64> {
    let mut out = Vec::new();
    for part in iter_content_parts(content) {
        if let ContentPart::Image { data, mime } = part {
            out.push(hash_image_part(data, mime));
        }
    }
    out
}

fn image_hashes_match_subsequence(content: Option<&Value>, expected: &[u64]) -> bool {
    let mut hi = 0usize;
    for part in iter_content_parts(content) {
        if let ContentPart::Image { data, mime } = part {
            if expected.is_empty() || hi >= expected.len() {
                return false;
            }
            let h = hash_image_part(data, mime);
            let mut found = false;
            while hi < expected.len() {
                let cur = expected[hi];
                hi += 1;
                if cur == h {
                    found = true;
                    break;
                }
            }
            if !found {
                return false;
            }
        }
    }
    true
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

fn line_is_omp_pruning_marker(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("[cut: local://")
        || trimmed.starts_with("[display only: compacted/trimmed")
        || ((trimmed.starts_with("... (") || trimmed.starts_with('['))
            && trimmed.contains("lines: read local://"))
}

fn str_has_omp_pruning_marker(s: &str) -> bool {
    s.lines().any(line_is_omp_pruning_marker)
}

fn content_has_omp_pruning_marker(content: Option<&Value>) -> bool {
    iter_content_parts(content).any(|part| match part {
        ContentPart::Text(t) => str_has_omp_pruning_marker(t),
        _ => false,
    })
}

fn hash_normalized_text_content(content: Option<&Value>) -> u64 {
    let mut h = DefaultHasher::new();
    for part in iter_content_parts(content) {
        match part {
            ContentPart::Text(t) => {
                let cleaned = strip_image_omission_markers(t);
                let trimmed = cleaned.trim();
                if !trimmed.is_empty() {
                    "t".hash(&mut h);
                    trimmed.hash(&mut h);
                }
            }
            ContentPart::Image { .. } => {}
            ContentPart::ToolCall { name, arguments } => {
                "toolCall".hash(&mut h);
                name.hash(&mut h);
                if let Some(args) = arguments {
                    hash_json_value(args, &mut h);
                }
            }
            ContentPart::Thinking => {}
            ContentPart::Other(val) => {
                "other".hash(&mut h);
                hash_json_value(val, &mut h);
            }
        }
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
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            "text".hash(h);
                            t.hash(h);
                        }
                    }
                    Some("toolCall") => {
                        "toolCall".hash(h);
                        item.get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .hash(h);
                        item.get("name")
                            .and_then(Value::as_str)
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let bash_trimmed =
            json!({"role": "bashExecution", "command": "ls", "output": "a\n[cut: local://1.log]"});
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
    fn mid_line_pruning_marker_prose_does_not_bypass_body_hash() {
        let mut bash_sync = ConversationSync::new();
        let bash1 = json!({"role": "bashExecution", "command": "rg marker", "output": "initial"});
        bash_sync.commit(std::slice::from_ref(&bash1));

        let mid_line_code = json!({
            "role": "bashExecution",
            "command": "rg marker",
            "output": "let s = \"[cut: local://1.log]\"; // prose mention"
        });
        assert!(!bash_sync.prefix_matches(&[mid_line_code]));

        let mut tool_sync = ConversationSync::new();
        let tool1 = json!({
            "role": "toolResult",
            "toolName": "grep",
            "isError": false,
            "content": [{"type": "text", "text": "original"}]
        });
        tool_sync.commit(std::slice::from_ref(&tool1));

        let tool_mid_line = json!({
            "role": "toolResult",
            "toolName": "grep",
            "isError": false,
            "content": [{"type": "text", "text": "docs mention [cut: local://9.log] inline"}]
        });
        assert!(!tool_sync.prefix_matches(&[tool_mid_line]));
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
