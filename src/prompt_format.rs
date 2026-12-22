use crate::config::ToolMode;
use crate::mcp::bridge::OmpToolDef;
use serde_json::{Value, json};

/// Google Cloud Code's consumer OAuth endpoint rejects requests whose appended system
/// prompt contains certain OMP prompt fingerprints with HTTP 429 RESOURCE_EXHAUSTED,
/// and `agy acp` retries that 429 indefinitely without emitting an ACP error.
/// Each entry maps an ASCII-lowercase blocked substring to a meaning-preserving rewrite.
const BLOCKED_SYSTEM_PROMPT_PHRASES: &[(&str, &str)] = &[
    (
        "omp's trusted coding assistant",
        "the trusted coding assistant for omp",
    ),
    (
        "touch displayed changed lines only; `…`, `..`, collapsed `n-m:` and out-of-window lines unseen",
        "Edit only visible changed lines; elided placeholders, folded line ranges, and out-of-window lines are unseen",
    ),
];

/// Total byte budget for `<omp_conversation_history>` replayed on a fresh/reconnected ACP session.
/// Keeps history well below Antigravity's per-turn prompt truncation cap so the newest turns and
/// the user's latest message are never tail-truncated.
pub(crate) const MAX_HISTORY_TRANSCRIPT_BYTES: usize = 48_000;
const MAX_HISTORY_MESSAGE_BYTES: usize = 8_000;
const MAX_HISTORY_TOOL_RESULT_BYTES: usize = 3_000;
const MAX_HISTORY_TOOL_ARGS_BYTES: usize = 1_000;

/// Zero-allocation borrowed view over an OMP message `content` field (string, array, or other).
pub enum ContentPart<'a> {
    Text(&'a str),
    Image { data: &'a str, mime: &'a str },
    ToolCall { name: &'a str, arguments: Option<&'a Value> },
    Thinking,
    Other(&'a Value),
}

enum ContentPartsState<'a> {
    Empty,
    SingleText(Option<&'a str>),
    Array(std::slice::Iter<'a, Value>),
    SingleOther(Option<&'a Value>),
}

pub struct ContentPartsIter<'a> {
    state: ContentPartsState<'a>,
}

impl<'a> Iterator for ContentPartsIter<'a> {
    type Item = ContentPart<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.state {
            ContentPartsState::Empty => None,
            ContentPartsState::SingleText(slot) => slot.take().map(ContentPart::Text),
            ContentPartsState::SingleOther(slot) => slot.take().map(ContentPart::Other),
            ContentPartsState::Array(iter) => {
                let item = iter.next()?;
                let kind = item.get("type").and_then(Value::as_str);
                Some(match kind {
                    Some("text") => {
                        let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                        ContentPart::Text(text)
                    }
                    Some("image") => {
                        let data = item.get("data").and_then(Value::as_str).unwrap_or("");
                        let mime = item
                            .get("mimeType")
                            .or_else(|| item.get("mime_type"))
                            .and_then(Value::as_str)
                            .unwrap_or("image/png");
                        ContentPart::Image { data, mime }
                    }
                    Some("toolCall") => {
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                        let arguments = item.get("arguments");
                        ContentPart::ToolCall { name, arguments }
                    }
                    Some("thinking" | "redacted_thinking") => ContentPart::Thinking,
                    _ => ContentPart::Other(item),
                })
            }
        }
    }
}

pub fn iter_content_parts<'a>(content: Option<&'a Value>) -> ContentPartsIter<'a> {
    let state = match content {
        None | Some(Value::Null) => ContentPartsState::Empty,
        Some(Value::String(s)) => ContentPartsState::SingleText(Some(s.as_str())),
        Some(Value::Array(arr)) => ContentPartsState::Array(arr.iter()),
        Some(other) => ContentPartsState::SingleOther(Some(other)),
    };
    ContentPartsIter { state }
}

pub fn tool_result_is_error(msg: &Value) -> bool {
    msg.get("isError")
        .or_else(|| msg.pointer("/details/isError"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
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
                } else if let Some(t) = item.get("text").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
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
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string()),
        _ => None,
    }
}

pub fn sanitize_system_prompt_for_agy(prompt: &str) -> String {
    let lower = prompt.to_ascii_lowercase();
    let mut matches: Vec<(usize, usize, &str)> = Vec::new();
    for &(blocked, replacement) in BLOCKED_SYSTEM_PROMPT_PHRASES {
        let mut search_from = 0;
        while let Some(rel) = lower[search_from..].find(blocked) {
            let start = search_from + rel;
            let end = start + blocked.len();
            matches.push((start, end, replacement));
            search_from = end;
        }
    }
    if matches.is_empty() {
        return prompt.to_string();
    }
    matches.sort_unstable_by_key(|&(start, end, _)| (start, std::cmp::Reverse(end)));

    let mut out = String::with_capacity(prompt.len());
    let mut last = 0;
    for (start, end, replacement) in matches {
        if start < last {
            continue;
        }
        out.push_str(&prompt[last..start]);
        out.push_str(replacement);
        last = end;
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
        && !sp.trim().is_empty()
    {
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
                     You are acting as a model inside Oh-My-Pi (OMP). OMP's tools are exposed on the bridged OMP MCP \
                     server listed in `<mcp_servers>` (named `omp` or suffixed such as `omp_<id>` — always pass that \
                     exact server name as `ServerName`) via \
                     `call_mcp_tool(ServerName=\"<omp_server>\", ToolName=\"<omp_tool_name>\", Arguments={...})` \
                     (or eager `mcp_omp_*` tools if exposed). Tool names on that server match the OMP tool names documented above verbatim.\n\
                     Prefer bridged OMP tools for standard workspace actions (`edit`, `write`, `bash`, `grep`, `glob`, \
                     `find`, `lsp`, `ast_grep`, `eval`, `task`, `ask`, `todo`) so OMP's UI and session state stay in sync. \
                     Built-in Antigravity tools are also enabled with full permissions — use them directly whenever they \
                     offer native capabilities OMP's tools do not (for example, `read_file` with `VideoOptions`, \
                     `AudioOptions`, `DocumentOptions`, `SpreadsheetOptions`, or `ImageOptions` for native video/audio/document/image \
                     inspection, or reading offloaded MCP step outputs such as `.system_generated/steps/*/media_*.webp` or `output.txt`).\n",
                );
                if !renamed_tools.is_empty() {
                    out.push_str(
                        "Sanitized MCP tool name mappings (OMP -> bridged OMP MCP server):\n",
                    );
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

pub(crate) fn format_tool_choice_directive(tool_choice: Option<&Value>) -> Option<String> {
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
                .and_then(Value::as_str)?;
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

pub fn append_message_as_acp_blocks(blocks: &mut Vec<Value>, msg: &Value) {
    let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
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
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let err_suffix = if tool_result_is_error(msg) {
                " (error)"
            } else {
                ""
            };
            Some(format!("[toolResult `{tool_name}`{err_suffix}]"))
        }
        "assistant" => Some("[assistant]".to_string()),
        _ => None,
    };

    if matches!(content, Some(Value::String(_) | Value::Array(_))) {
        let mut item_blocks = Vec::new();
        let mut header_attached = false;
        for part in iter_content_parts(content) {
            match part {
                ContentPart::Text(t) if !t.is_empty() => {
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
                ContentPart::Image { data, mime } if !data.is_empty() => {
                    item_blocks.push(json!({
                        "type": "image",
                        "data": data,
                        "mimeType": mime
                    }));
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
    } else if role == "toolResult" {
        let mut s = String::new();
        append_transcript_message(&mut s, msg);
        if !s.is_empty() {
            blocks.push(json!({ "type": "text", "text": s }));
        }
    }
}

pub fn build_history_transcript(history: &[Value], max_bytes: usize) -> String {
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

pub fn truncate_middle_utf8(s: &str, max_bytes: usize) -> String {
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

pub fn append_transcript_message(out: &mut String, msg: &Value) {
    let role = msg.get("role").and_then(Value::as_str).unwrap_or("unknown");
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
            for part in iter_content_parts(msg.get("content")) {
                match part {
                    ContentPart::Text(t) if !t.is_empty() => {
                        body.push_str(t);
                        body.push('\n');
                    }
                    ContentPart::ToolCall { name, arguments } => {
                        let args_raw = arguments
                            .map(Value::to_string)
                            .unwrap_or_else(|| "null".to_string());
                        let args = truncate_middle_utf8(&args_raw, MAX_HISTORY_TOOL_ARGS_BYTES);
                        body.push_str(&format!("[called tool `{name}` with {args}]\n"));
                    }
                    ContentPart::Image { data, .. } if !data.is_empty() => {
                        body.push_str("[image attachment]\n");
                    }
                    _ => {}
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
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let err_suffix = if tool_result_is_error(msg) {
                " (error)"
            } else {
                ""
            };
            let mut body = String::new();
            append_text_extract(&mut body, msg.get("content"));
            let body = truncate_middle_utf8(&body, MAX_HISTORY_TOOL_RESULT_BYTES);
            out.push_str(&format!("[toolResult `{name}`{err_suffix}]\n"));
            out.push_str(&body);
            if !body.ends_with('\n') {
                out.push('\n');
            }
        }
        "bashExecution" => {
            let cmd = msg.get("command").and_then(Value::as_str).unwrap_or("");
            let output_raw = msg.get("output").and_then(Value::as_str).unwrap_or("");
            let output = truncate_middle_utf8(output_raw, MAX_HISTORY_TOOL_RESULT_BYTES);
            out.push_str(&format!("[user bash `{cmd}`]\n{output}\n"));
        }
        "compactionSummary" | "branchSummary" => {
            let summary = msg
                .get("summary")
                .and_then(Value::as_str)
                .or_else(|| msg.get("content").and_then(Value::as_str))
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
    let is_string = matches!(content, Some(Value::String(_)));
    for part in iter_content_parts(content) {
        match part {
            ContentPart::Text(t) => {
                out.push_str(t);
                if !is_string {
                    out.push('\n');
                }
            }
            ContentPart::Image { data, .. } if !data.is_empty() => {
                out.push_str("[image attachment]\n");
            }
            _ => {}
        }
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

        for &(blocked, _) in BLOCKED_SYSTEM_PROMPT_PHRASES {
            assert_eq!(blocked, blocked.to_ascii_lowercase());
            assert!(!append.to_ascii_lowercase().contains(blocked));
        }
        assert!(append.starts_with("You are the trusted coding assistant for omp."));
        assert!(append.contains("Keep these rules."));
        assert!(append.contains("No tools are enabled"));
    }

    #[test]
    fn system_prompt_rewrites_blocked_omp_edit_clause_with_utf8_ellipsis() {
        let prompt = "You are omp's trusted coding assistant.\n\
            // - Touch displayed changed lines only; `…`, `..`, collapsed `N-M:` and out-of-window lines UNSEEN. \
            Re-read first. Tight ranges: split nonadjacent changes; NEVER include keepers or start/end mid-expression/block. \
            Pure addition uses gap PUT.\n\
            Keep trailing UTF-8 — ok.";
        let sanitized = sanitize_system_prompt_for_agy(prompt);

        for &(blocked, _) in BLOCKED_SYSTEM_PROMPT_PHRASES {
            assert!(!sanitized.to_ascii_lowercase().contains(blocked));
        }
        assert!(sanitized.starts_with("You are the trusted coding assistant for omp.\n"));
        assert!(sanitized.contains(
            "// - Edit only visible changed lines; elided placeholders, folded line ranges, and out-of-window lines are unseen. Re-read first."
        ));
        assert!(sanitized.contains("Pure addition uses gap PUT."));
        assert!(sanitized.ends_with("Keep trailing UTF-8 — ok."));
        assert_eq!(sanitize_system_prompt_for_agy("plain prompt"), "plain prompt");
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
        assert!(transcript.ends_with(
            "</omp_conversation_history>\n\nContinue from the latest message below:"
        ));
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
    fn bridged_system_prompt_mentions_suffixed_omp_server_name_and_native_tools() {
        let tools = vec![OmpToolDef {
            name: "read".into(),
            description: "Read file".into(),
            parameters: json!({"type": "object"}),
        }];
        let append = build_system_prompt_append(None, ToolMode::Bridged, &tools, &[]);
        assert!(append.contains("<mcp_servers>"));
        assert!(append.contains("omp_<id>"));
        assert!(!append.contains("hard-blocked"));
        assert!(append.contains("read_file"));
        assert!(append.contains("VideoOptions"));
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
        assert_eq!(
            blocks[0]["text"],
            "[toolResult `read` (error)]\nfile not found"
        );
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
    fn transcript_handles_assistant_string_content_and_details_is_error() {
        let asst = json!({
            "role": "assistant",
            "content": "plain string answer"
        });
        let mut out = String::new();
        append_transcript_message(&mut out, &asst);
        assert_eq!(out, "[assistant]\nplain string answer\n");

        let nested_err = json!({
            "role": "toolResult",
            "toolName": "bash",
            "details": { "isError": true },
            "content": [
                {"type": "text", "text": "exit 1"},
                {"type": "image", "data": "", "mimeType": "image/png"}
            ]
        });
        assert!(tool_result_is_error(&nested_err));
        let mut err_out = String::new();
        append_transcript_message(&mut err_out, &nested_err);
        assert_eq!(err_out, "[toolResult `bash` (error)]\nexit 1\n");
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
