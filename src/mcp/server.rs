use crate::mcp::bridge::SessionBridge;
use anyhow::Result;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tracing::{debug, warn};

#[derive(Clone)]
struct ServerState {
    bridges: Arc<RwLock<HashMap<String, Arc<SessionBridge>>>>,
    tool_timeout: Duration,
}

pub struct LoopbackMcpServer {
    addr: SocketAddr,
    bridges: Arc<RwLock<HashMap<String, Arc<SessionBridge>>>>,
    _task: tokio::task::JoinHandle<()>,
}

impl LoopbackMcpServer {
    pub async fn start(tool_timeout_secs: u64) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let bridges = Arc::new(RwLock::new(HashMap::new()));
        let state = ServerState {
            bridges: Arc::clone(&bridges),
            tool_timeout: Duration::from_secs(tool_timeout_secs.max(10)),
        };

        let app = Router::new()
            .route(
                "/mcp/{bridge_id}",
                post(handle_mcp_post)
                    .get(handle_mcp_get)
                    .delete(handle_mcp_delete),
            )
            .with_state(state);

        let task = tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                warn!("loopback MCP server stopped with error: {err}");
            }
        });

        Ok(Self {
            addr,
            bridges,
            _task: task,
        })
    }

    pub fn url_for(&self, bridge_id: &str) -> String {
        format!("http://{}/mcp/{}", self.addr, bridge_id)
    }

    pub async fn register(&self, bridge: Arc<SessionBridge>) {
        self.bridges
            .write()
            .await
            .insert(bridge.bridge_id.clone(), bridge);
    }

    pub async fn unregister(&self, bridge_id: &str) {
        if let Some(b) = self.bridges.write().await.remove(bridge_id) {
            b.close().await;
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn verify_bearer(headers: &HeaderMap, expected_token: &str) -> bool {
    let Some(raw) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(token) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(token.as_bytes(), expected_token.as_bytes())
}

async fn handle_mcp_get() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

async fn handle_mcp_delete(
    State(state): State<ServerState>,
    AxumPath(bridge_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let bridge = { state.bridges.read().await.get(&bridge_id).cloned() };
    let Some(bridge) = bridge else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !verify_bearer(&headers, &bridge.bearer_token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    StatusCode::OK.into_response()
}

async fn handle_mcp_post(
    State(state): State<ServerState>,
    AxumPath(bridge_id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let bridge = { state.bridges.read().await.get(&bridge_id).cloned() };
    let Some(bridge) = bridge else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "jsonrpc": "2.0",
                "error": { "code": -32004, "message": "Unknown bridge session" }
            })),
        )
            .into_response();
    };

    if !verify_bearer(&headers, &bridge.bearer_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "jsonrpc": "2.0",
                "error": { "code": -32001, "message": "Unauthorized" }
            })),
        )
            .into_response();
    }

    let method = body
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let id = body.get("id").cloned();
    debug!(bridge_id = %bridge_id, method = %method, has_id = id.is_some(), "MCP <- POST");

    // JSON-RPC notifications (no id) get 202 Accepted per MCP Streamable HTTP spec
    if id.is_none() {
        debug!(bridge_id = %bridge_id, method = %method, "received MCP notification");
        return StatusCode::ACCEPTED.into_response();
    }
    let id = id.unwrap();

    match method {
        "initialize" => {
            let requested_version = body
                .pointer("/params/protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2025-03-26");
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": requested_version,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "agyrs-omp-bridge",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }))
            .into_response()
        }
        "ping" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        }))
        .into_response(),
        "tools/list" => {
            let tools = bridge.list_mcp_tools().await;
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": tools
                }
            }))
            .into_response()
        }
        "tools/call" => {
            let tool_name = body
                .pointer("/params/name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let arguments = body
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            match bridge.enqueue_mcp_call(&tool_name, arguments).await {
                Ok((_call_id, rx)) => {
                    match tokio::time::timeout(state.tool_timeout, rx).await {
                        Ok(Ok(res)) => Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": res.content,
                                "isError": res.is_error
                            }
                        }))
                        .into_response(),
                        Ok(Err(_)) => Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": "Tool execution cancelled" }],
                                "isError": true
                            }
                        }))
                        .into_response(),
                        Err(_) => Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": "Tool execution timed out waiting for OMP" }],
                                "isError": true
                            }
                        }))
                        .into_response(),
                    }
                }
                Err(err_msg) => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": err_msg }],
                        "isError": true
                    }
                }))
                .into_response(),
            }
        }
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}")
            }
        }))
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::bridge::{McpToolResult, OmpToolDef};

    #[tokio::test]
    async fn loopback_mcp_auth_and_tools_call_roundtrip() {
        let srv = LoopbackMcpServer::start(10).await.unwrap();
        let bridge = SessionBridge::new(&[OmpToolDef {
            name: "echo".into(),
            description: "Echo input".into(),
            parameters: json!({"type": "object", "properties": {"msg": {"type": "string"}}}),
        }]);
        srv.register(Arc::clone(&bridge)).await;
        let url = srv.url_for(&bridge.bridge_id);
        let client = reqwest::Client::new();

        // Missing auth -> 401
        let unauth = client
            .post(&url)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Authorized tools/list -> returns omp_echo
        let list_res: Value = client
            .post(&url)
            .header("Authorization", format!("Bearer {}", bridge.bearer_token))
            .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list_res["result"]["tools"][0]["name"], "omp_echo");

        // tools/call pauses until bridge resolves it
        let bridge_clone = Arc::clone(&bridge);
        let resolver = tokio::spawn(async move {
            bridge_clone.call_notify.notified().await;
            let calls = bridge_clone.take_unemitted_calls().await;
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].omp_name, "echo");
            bridge_clone
                .resolve_tool_result(
                    &calls[0].id,
                    McpToolResult {
                        content: vec![json!({"type": "text", "text": "PONG"})],
                        is_error: false,
                    },
                )
                .await;
        });

        let call_res: Value = client
            .post(&url)
            .header("Authorization", format!("Bearer {}", bridge.bearer_token))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "omp_echo", "arguments": { "msg": "ping" } }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        resolver.await.unwrap();
        assert_eq!(call_res["result"]["content"][0]["text"], "PONG");
        assert_eq!(call_res["result"]["isError"], false);
    }
}
