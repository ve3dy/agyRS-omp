use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{Mutex, Notify, oneshot};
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
    #[allow(dead_code)]
    pub mcp_name: String,
    pub arguments: Value,
}

struct PendingEntry {
    call: EmittedToolCall,
    emitted: bool,
    responder: Option<oneshot::Sender<McpToolResult>>,
}

struct BridgeInner {
    tools: Vec<McpToolDef>,
    mcp_to_omp: HashMap<String, String>,
    omp_to_mcp: HashMap<String, String>,
    pending: Vec<PendingEntry>,
    closed: bool,
}

pub struct SessionBridge {
    pub bridge_id: String,
    pub bearer_token: String,
    inner: Mutex<BridgeInner>,
    pub call_notify: Arc<Notify>,
}

impl SessionBridge {
    pub fn new(omp_tools: &[OmpToolDef]) -> Arc<Self> {
        let bridge_id = Uuid::new_v4().to_string();
        let bearer_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let (tools, mcp_to_omp, omp_to_mcp) = build_mcp_tool_table(omp_tools);

        Arc::new(Self {
            bridge_id,
            bearer_token,
            inner: Mutex::new(BridgeInner {
                tools,
                mcp_to_omp,
                omp_to_mcp,
                pending: Vec::new(),
                closed: false,
            }),
            call_notify: Arc::new(Notify::new()),
        })
    }

    #[allow(dead_code)]
    pub async fn update_tools(&self, omp_tools: &[OmpToolDef]) {
        let (tools, mcp_to_omp, omp_to_mcp) = build_mcp_tool_table(omp_tools);
        let mut inner = self.inner.lock().await;
        inner.tools = tools;
        inner.mcp_to_omp = mcp_to_omp;
        inner.omp_to_mcp = omp_to_mcp;
    }

    pub async fn list_mcp_tools(&self) -> Vec<McpToolDef> {
        self.inner.lock().await.tools.clone()
    }

    pub async fn omp_to_mcp_map(&self) -> HashMap<String, String> {
        self.inner.lock().await.omp_to_mcp.clone()
    }

    /// Called by the HTTP MCP server when `agy acp` invokes `tools/call`.
    /// Registers the pending call and returns a receiver that resolves once OMP executes the tool.
    pub async fn enqueue_mcp_call(
        &self,
        mcp_name: &str,
        arguments: Value,
    ) -> Result<(String, oneshot::Receiver<McpToolResult>), String> {
        let mut inner = self.inner.lock().await;
        if inner.closed {
            return Err("OMP bridge session is closed".to_string());
        }
        let omp_name = inner
            .mcp_to_omp
            .get(mcp_name)
            .cloned()
            .ok_or_else(|| format!("Unknown bridged OMP tool: {mcp_name}"))?;

        let call_id = format!("agyrs_tc_{}", Uuid::new_v4().simple());
        let (tx, rx) = oneshot::channel();
        inner.pending.push(PendingEntry {
            call: EmittedToolCall {
                id: call_id.clone(),
                omp_name,
                mcp_name: mcp_name.to_string(),
                arguments: normalize_arguments(arguments),
            },
            emitted: false,
            responder: Some(tx),
        });
        drop(inner);
        self.call_notify.notify_one();
        Ok((call_id, rx))
    }

    /// Check if there are any newly arrived tool calls not yet emitted to OMP.
    pub async fn has_unemitted_calls(&self) -> bool {
        let inner = self.inner.lock().await;
        inner.pending.iter().any(|p| !p.emitted)
    }

    /// Drain-mark all currently un-emitted tool calls as emitted and return them to yield to OMP.
    pub async fn take_unemitted_calls(&self) -> Vec<EmittedToolCall> {
        let mut inner = self.inner.lock().await;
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
    /// Returns true if the call_id matched a pending call.
    pub async fn resolve_tool_result(&self, call_id: &str, result: McpToolResult) -> bool {
        let mut inner = self.inner.lock().await;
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

    /// Check whether a given call_id is currently awaiting a result in this bridge.
    pub async fn has_pending_call_id(&self, call_id: &str) -> bool {
        let inner = self.inner.lock().await;
        inner.pending.iter().any(|p| p.call.id == call_id)
    }

    /// Fail all pending tool calls (e.g. on user abort, timeout, or session reset) so `agy acp` unblocks cleanly.
    pub async fn fail_all_pending(&self, reason: &str) {
        let mut inner = self.inner.lock().await;
        for mut entry in inner.pending.drain(..) {
            if let Some(tx) = entry.responder.take() {
                let _ = tx.send(McpToolResult {
                    content: vec![json!({ "type": "text", "text": reason })],
                    is_error: true,
                });
            }
        }
    }

    pub async fn close(&self) {
        let mut inner = self.inner.lock().await;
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
    let mut used_names = HashSet::new();

    for tool in omp_tools {
        let base = format!("omp_{}", sanitize_tool_name(&tool.name));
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

pub fn fingerprint_tools(omp_tools: &[OmpToolDef]) -> String {
    let mut parts: Vec<String> = omp_tools
        .iter()
        .map(|t| {
            format!(
                "{}:{}:{}",
                t.name,
                t.description.len(),
                serde_json::to_string(&t.parameters).unwrap_or_default()
            )
        })
        .collect();
    parts.sort();
    parts.join("|")
}

/// Convert an OMP `toolResult` content array into MCP `content` blocks (preserving text + images!).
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
        let (id1, rx1) = bridge
            .enqueue_mcp_call("omp_read", json!({"path": "a.rs"}))
            .await
            .unwrap();
        let (id2, rx2) = bridge
            .enqueue_mcp_call("omp_ast_edit", json!({"pattern": "foo"}))
            .await
            .unwrap();

        let batch = bridge.take_unemitted_calls().await;
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].omp_name, "read");
        assert_eq!(batch[1].omp_name, "ast_edit");

        assert!(
            bridge
                .resolve_tool_result(
                    &id1,
                    McpToolResult {
                        content: vec![json!({"type": "text", "text": "file-a"})],
                        is_error: false
                    }
                )
                .await
        );
        assert!(
            bridge
                .resolve_tool_result(
                    &id2,
                    McpToolResult {
                        content: vec![json!({"type": "text", "text": "edited"})],
                        is_error: false
                    }
                )
                .await
        );

        let r1 = rx1.await.unwrap();
        let r2 = rx2.await.unwrap();
        assert_eq!(r1.content[0]["text"], "file-a");
        assert_eq!(r2.content[0]["text"], "edited");
    }

    #[test]
    fn sanitize_and_dedup_tool_names() {
        let tools = vec![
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
        assert_eq!(defs.len(), 2);
        assert_ne!(defs[0].name, defs[1].name);
        assert_eq!(m2o.get(&defs[0].name).unwrap(), "mcp:foo.bar");
        assert_eq!(m2o.get(&defs[1].name).unwrap(), "mcp_foo_bar");
        assert_eq!(defs[0].input_schema["type"], "object");
    }
}
