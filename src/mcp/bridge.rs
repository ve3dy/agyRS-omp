use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, oneshot};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmpToolDef {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub parameters: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolResult {
    pub content: Vec<Value>,
    #[serde(default)]
    pub is_error: bool,
}

#[derive(Debug, Clone)]
pub struct EmittedToolCall {
    pub id: String,
    pub omp_name: String,
    pub arguments: Value,
}

struct PendingEntry {
    call: EmittedToolCall,
    emitted: bool,
    responder: Option<oneshot::Sender<McpToolResult>>,
}

struct BridgeInner {
    tools_json: Arc<Value>,
    mcp_to_omp: HashMap<String, String>,
    omp_to_mcp: HashMap<String, String>,
    pending: Vec<PendingEntry>,
    closed: bool,
}

/// RAII lease returned by `SessionBridge::enqueue_mcp_call`.
/// If dropped without being disarmed (e.g., on HTTP timeout or client disconnect), it synchronously
/// evicts the orphaned `PendingEntry` so stale call IDs can never corrupt future turn resumption.
pub struct CallLease {
    bridge: Arc<SessionBridge>,
    call_id: String,
    armed: bool,
}

impl CallLease {
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CallLease {
    fn drop(&mut self) {
        if self.armed {
            self.bridge.evict_pending(&self.call_id);
        }
    }
}

/// Deep in-process tool call bridge between the loopback HTTP MCP server and the ACP turn driver.
/// Hides synchronization primitives (`Notify`, pending state) and enforces timeout cleanup via `CallLease`.
pub struct SessionBridge {
    pub bridge_id: String,
    pub bearer_token: String,
    inner: Mutex<BridgeInner>,
    call_notify: Notify,
}

impl SessionBridge {
    pub fn new(omp_tools: &[OmpToolDef]) -> Arc<Self> {
        let bridge_id = Uuid::new_v4().to_string();
        let bearer_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let (tools, mcp_to_omp, omp_to_mcp) = build_mcp_tool_table(omp_tools);
        let tools_json = Arc::new(serde_json::to_value(&tools).unwrap_or_else(|_| json!([])));

        Arc::new(Self {
            bridge_id,
            bearer_token,
            inner: Mutex::new(BridgeInner {
                tools_json,
                mcp_to_omp,
                omp_to_mcp,
                pending: Vec::new(),
                closed: false,
            }),
            call_notify: Notify::new(),
        })
    }

    pub fn list_mcp_tools_json(&self) -> Arc<Value> {
        Arc::clone(&self.inner.lock().unwrap_or_else(|e| e.into_inner()).tools_json)
    }

    /// Return only tools whose sanitized MCP name differs from their original OMP name.
    pub fn renamed_tools(&self) -> Vec<(String, String)> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut pairs: Vec<(String, String)> = inner
            .omp_to_mcp
            .iter()
            .filter(|(omp, mcp)| omp != mcp)
            .map(|(omp, mcp)| (omp.clone(), mcp.clone()))
            .collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs
    }

    /// Called by the HTTP MCP server when `agy acp` invokes `tools/call`.
    /// Registers the pending call and returns an RAII `CallLease` plus result receiver.
    pub fn enqueue_mcp_call(
        self: &Arc<Self>,
        mcp_name: &str,
        arguments: Value,
    ) -> Result<(CallLease, oneshot::Receiver<McpToolResult>), String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return Err("OMP bridge session is closed".to_string());
        }
        let omp_name = inner
            .mcp_to_omp
            .get(mcp_name)
            .cloned()
            .or_else(|| {
                // Backward-compatible fallback if model still prepends `omp_`
                mcp_name
                    .strip_prefix("omp_")
                    .and_then(|stripped| inner.mcp_to_omp.get(stripped).cloned())
            })
            .ok_or_else(|| format!("Unknown bridged OMP tool: {mcp_name}"))?;

        let call_id = format!("agyrs_tc_{}", Uuid::new_v4().simple());
        let (tx, rx) = oneshot::channel();
        inner.pending.push(PendingEntry {
            call: EmittedToolCall {
                id: call_id.clone(),
                omp_name,
                arguments: normalize_arguments(arguments),
            },
            emitted: false,
            responder: Some(tx),
        });
        drop(inner);
        self.call_notify.notify_waiters();

        let lease = CallLease {
            bridge: Arc::clone(self),
            call_id,
            armed: true,
        };
        Ok((lease, rx))
    }

    fn evict_pending(&self, call_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = inner.pending.iter().position(|p| p.call.id == call_id) {
            inner.pending.remove(pos);
        }
    }

    /// Race-free wait until at least one un-emitted bridged tool call is queued.
    /// Uses `Notify::notified().enable()` before checking `pending`, eliminating lost wakeups
    /// and removing any need for callers to touch `Notify` directly.
    pub async fn wait_until_unemitted(&self) {
        loop {
            let notified = self.call_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.has_unemitted_calls() {
                return;
            }
            notified.await;
        }
    }

    pub fn has_unemitted_calls(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.pending.iter().any(|p| !p.emitted)
    }

    /// Mark all currently un-emitted tool calls as emitted and return them to yield to OMP.
    pub fn take_unemitted_calls(&self) -> Vec<EmittedToolCall> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for entry in &mut inner.pending {
            if !entry.emitted {
                entry.emitted = true;
                out.push(entry.call.clone());
            }
        }
        out
    }

    /// Resolve a paused MCP tool call when OMP returns its `toolResult`.
    pub fn resolve_tool_result(&self, call_id: &str, result: McpToolResult) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = inner.pending.iter().position(|p| p.call.id == call_id) {
            let mut entry = inner.pending.remove(pos);
            if let Some(tx) = entry.responder.take() {
                let _ = tx.send(result);
            }
            true
        } else {
            false
        }
    }

    pub fn has_pending_call_id(&self, call_id: &str) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.pending.iter().any(|p| p.call.id == call_id)
    }

    pub fn pending_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .len()
    }

    /// Fail all still-pending tool calls (e.g. on user abort, partial-batch steering, or reset).
    pub fn fail_all_pending(&self, reason: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for mut entry in inner.pending.drain(..) {
            if let Some(tx) = entry.responder.take() {
                let _ = tx.send(McpToolResult {
                    content: vec![json!({ "type": "text", "text": reason })],
                    is_error: true,
                });
            }
        }
    }

    /// Fail any previously emitted calls that OMP did not return a `toolResult` for on resumption,
    /// while preserving newly queued un-emitted calls (`emitted == false`) so sibling MCP calls
    /// that arrived after the previous coalesce window can still be yielded immediately.
    pub fn fail_unresolved_emitted(&self, reason: &str) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut remaining = Vec::with_capacity(inner.pending.len());
        let mut failed = 0usize;
        for mut entry in inner.pending.drain(..) {
            if entry.emitted {
                failed += 1;
                if let Some(tx) = entry.responder.take() {
                    let _ = tx.send(McpToolResult {
                        content: vec![json!({ "type": "text", "text": reason })],
                        is_error: true,
                    });
                }
            } else {
                remaining.push(entry);
            }
        }
        inner.pending = remaining;
        failed
    }

    pub fn close(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.closed = true;
        for mut entry in inner.pending.drain(..) {
            if let Some(tx) = entry.responder.take() {
                let _ = tx.send(McpToolResult {
                    content: vec![json!({ "type": "text", "text": "OMP session closed" })],
                    is_error: true,
                });
            }
        }
    }
}

/// Expose OMP tools under their direct sanitized names on MCP server `omp` (e.g. `read`, `bash`,
/// `edit`, `ast_edit`), eliminating redundant `omp_` renaming friction against OMP's system prompt.
pub fn build_mcp_tool_table(
    omp_tools: &[OmpToolDef],
) -> (
    Vec<McpToolDef>,
    HashMap<String, String>,
    HashMap<String, String>,
) {
    let mut defs = Vec::with_capacity(omp_tools.len());
    let mut mcp_to_omp = HashMap::with_capacity(omp_tools.len());
    let mut omp_to_mcp = HashMap::with_capacity(omp_tools.len());
    let mut used_names = HashSet::with_capacity(omp_tools.len());

    for tool in omp_tools {
        let base = sanitize_tool_name(&tool.name);
        let mut candidate = base.clone();
        let mut suffix = 2usize;
        while used_names.contains(&candidate) {
            candidate = format!("{base}_{suffix}");
            suffix += 1;
        }
        used_names.insert(candidate.clone());
        mcp_to_omp.insert(candidate.clone(), tool.name.clone());
        omp_to_mcp.insert(tool.name.clone(), candidate.clone());

        let description = if tool.description.trim().is_empty() {
            format!("OMP tool `{}`", tool.name)
        } else {
            tool.description.clone()
        };

        defs.push(McpToolDef {
            name: candidate,
            description,
            input_schema: normalize_input_schema(&tool.parameters),
        });
    }

    (defs, mcp_to_omp, omp_to_mcp)
}

pub fn sanitize_tool_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "tool".to_string()
    } else {
        out
    }
}

fn normalize_arguments(v: Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(map),
        Value::Null => Value::Object(Map::new()),
        other => json!({ "value": other }),
    }
}

pub fn normalize_input_schema(schema: &Value) -> Value {
    let mut obj = match schema {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    obj.remove("$schema");
    if !obj.contains_key("type") {
        obj.insert("type".to_string(), Value::String("object".to_string()));
    }
    if obj.get("type").and_then(|v| v.as_str()) == Some("object") && !obj.contains_key("properties")
    {
        obj.insert("properties".to_string(), Value::Object(Map::new()));
    }
    Value::Object(obj)
}

/// Fast order-independent fingerprint over full tool names, descriptions, and schemas.
pub fn fingerprint_tools(omp_tools: &[OmpToolDef]) -> u64 {
    let mut per_tool: Vec<u64> = omp_tools
        .iter()
        .map(|t| {
            let mut h = DefaultHasher::new();
            t.name.hash(&mut h);
            t.description.hash(&mut h);
            hash_json_value(&t.parameters, &mut h);
            h.finish()
        })
        .collect();
    per_tool.sort_unstable();
    let mut combined = DefaultHasher::new();
    per_tool.len().hash(&mut combined);
    for h in per_tool {
        h.hash(&mut combined);
    }
    combined.finish()
}

pub fn hash_json_value(v: &Value, state: &mut impl Hasher) {
    match v {
        Value::Null => 0u8.hash(state),
        Value::Bool(b) => {
            1u8.hash(state);
            b.hash(state);
        }
        Value::Number(n) => {
            2u8.hash(state);
            n.to_string().hash(state);
        }
        Value::String(s) => {
            3u8.hash(state);
            s.hash(state);
        }
        Value::Array(arr) => {
            4u8.hash(state);
            arr.len().hash(state);
            for item in arr {
                hash_json_value(item, state);
            }
        }
        Value::Object(map) => {
            5u8.hash(state);
            map.len().hash(state);
            for (k, val) in map {
                k.hash(state);
                hash_json_value(val, state);
            }
        }
    }
}

/// Convert an OMP `toolResult` content array into MCP `content` blocks (preserving text + images).
pub fn omp_tool_result_to_mcp(content: &Value, is_error: bool) -> McpToolResult {
    let mut blocks = Vec::new();
    match content {
        Value::String(s) => {
            blocks.push(json!({ "type": "text", "text": s }));
        }
        Value::Array(arr) => {
            for item in arr {
                let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match kind {
                    "text" => {
                        let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        blocks.push(json!({ "type": "text", "text": text }));
                    }
                    "image" => {
                        let data = item.get("data").and_then(|v| v.as_str()).unwrap_or("");
                        let mime = item
                            .get("mimeType")
                            .or_else(|| item.get("mime_type"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("image/png");
                        if !data.is_empty() {
                            blocks.push(json!({
                                "type": "image",
                                "data": data,
                                "mimeType": mime
                            }));
                        }
                    }
                    _ => {
                        blocks.push(json!({ "type": "text", "text": item.to_string() }));
                    }
                }
            }
        }
        other if !other.is_null() => {
            blocks.push(json!({ "type": "text", "text": other.to_string() }));
        }
        _ => {}
    }

    if blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": "" }));
    }

    McpToolResult {
        content: blocks,
        is_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parallel_tool_calls_pause_and_resume() {
        let tools = vec![
            OmpToolDef {
                name: "read".into(),
                description: "Read file".into(),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            },
            OmpToolDef {
                name: "ast_edit".into(),
                description: "AST edit".into(),
                parameters: json!({}),
            },
        ];
        let bridge = SessionBridge::new(&tools);
        let (mut l1, rx1) = bridge
            .enqueue_mcp_call("read", json!({"path": "a.rs"}))
            .unwrap();
        let (mut l2, rx2) = bridge
            .enqueue_mcp_call("ast_edit", json!({"pattern": "foo"}))
            .unwrap();

        let batch = bridge.take_unemitted_calls();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].omp_name, "read");
        assert_eq!(batch[1].omp_name, "ast_edit");

        assert!(bridge.resolve_tool_result(
            &batch[0].id,
            McpToolResult {
                content: vec![json!({"type": "text", "text": "file-a"})],
                is_error: false
            }
        ));
        assert!(bridge.resolve_tool_result(
            &batch[1].id,
            McpToolResult {
                content: vec![json!({"type": "text", "text": "edited"})],
                is_error: false
            }
        ));
        l1.disarm();
        l2.disarm();

        let r1 = rx1.await.unwrap();
        let r2 = rx2.await.unwrap();
        assert_eq!(r1.content[0]["text"], "file-a");
        assert_eq!(r2.content[0]["text"], "edited");
    }

    #[test]
    fn dropping_call_lease_evicts_timed_out_pending_entry() {
        let tools = vec![OmpToolDef {
            name: "bash".into(),
            description: "Run bash".into(),
            parameters: json!({}),
        }];
        let bridge = SessionBridge::new(&tools);
        let (lease, _rx) = bridge.enqueue_mcp_call("bash", json!({"cmd": "sleep 999"})).unwrap();
        let batch = bridge.take_unemitted_calls();
        assert_eq!(batch.len(), 1);
        assert!(bridge.has_pending_call_id(&batch[0].id));

        // Simulate HTTP timeout dropping the lease
        drop(lease);
        assert!(!bridge.has_pending_call_id(&batch[0].id));
        assert_eq!(bridge.pending_count(), 0);
    }

    #[tokio::test]
    async fn fail_unresolved_emitted_preserves_newly_queued_unemitted_calls() {
        let tools = vec![OmpToolDef {
            name: "read".into(),
            description: "Read".into(),
            parameters: json!({}),
        }];
        let bridge = SessionBridge::new(&tools);
        let (mut l1, rx1) = bridge.enqueue_mcp_call("read", json!({"path": "a"})).unwrap();
        let (mut l2, rx2) = bridge.enqueue_mcp_call("read", json!({"path": "b"})).unwrap();
        let batch1 = bridge.take_unemitted_calls();
        assert_eq!(batch1.len(), 2);

        // A 3rd sibling call arrives after batch1 was already emitted.
        let (mut l3, rx3) = bridge.enqueue_mcp_call("read", json!({"path": "c"})).unwrap();

        // OMP returns only batch1[0], omitting batch1[1].
        assert!(bridge.resolve_tool_result(
            &batch1[0].id,
            McpToolResult {
                content: vec![json!({"type": "text", "text": "ok-a"})],
                is_error: false,
            }
        ));
        assert_eq!(bridge.fail_unresolved_emitted("omitted by host"), 1);

        let r1 = rx1.await.unwrap();
        assert!(!r1.is_error);
        let r2 = rx2.await.unwrap();
        assert!(r2.is_error);
        assert_eq!(r2.content[0]["text"], "omitted by host");

        // Unemitted 3rd call must still be queued and yieldable.
        let batch2 = bridge.take_unemitted_calls();
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2[0].arguments["path"], "c");
        assert!(bridge.resolve_tool_result(
            &batch2[0].id,
            McpToolResult {
                content: vec![json!({"type": "text", "text": "ok-c"})],
                is_error: false,
            }
        ));
        let r3 = rx3.await.unwrap();
        assert_eq!(r3.content[0]["text"], "ok-c");
        l1.disarm();
        l2.disarm();
        l3.disarm();
    }

    #[test]
    fn direct_naming_and_sanitization_dedup() {
        let tools = vec![
            OmpToolDef {
                name: "read".into(),
                description: "Read".into(),
                parameters: Value::Null,
            },
            OmpToolDef {
                name: "mcp:foo.bar".into(),
                description: "".into(),
                parameters: Value::Null,
            },
            OmpToolDef {
                name: "mcp_foo_bar".into(),
                description: "second".into(),
                parameters: Value::Null,
            },
        ];
        let (defs, m2o, _) = build_mcp_tool_table(&tools);
        assert_eq!(defs[0].name, "read");
        assert_ne!(defs[1].name, defs[2].name);
        assert_eq!(m2o.get(&defs[1].name).unwrap(), "mcp:foo.bar");
        assert_eq!(m2o.get(&defs[2].name).unwrap(), "mcp_foo_bar");
        assert_eq!(defs[0].input_schema["type"], "object");
    }

    #[test]
    fn fingerprint_detects_same_length_description_edits() {
        let a = vec![OmpToolDef {
            name: "read".into(),
            description: "aaaa".into(),
            parameters: json!({}),
        }];
        let b = vec![OmpToolDef {
            name: "read".into(),
            description: "bbbb".into(),
            parameters: json!({}),
        }];
        assert_ne!(fingerprint_tools(&a), fingerprint_tools(&b));
    }
}
