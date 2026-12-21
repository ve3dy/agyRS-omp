use crate::acp::protocol::JsonRpcError;
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

pub type IncomingRequestHandler = Arc<
    dyn Fn(String, Value) -> Pin<Box<dyn Future<Output = Result<Value, JsonRpcError>> + Send>>
        + Send
        + Sync,
>;

#[derive(Debug, Clone)]
pub struct IncomingNotification {
    pub method: String,
    pub params: Arc<Value>,
}

type PendingMap =
    Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value, JsonRpcError>>>>>;

struct PendingGuard {
    pending: PendingMap,
    id: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

fn drain_pending(pending: &PendingMap, code: i64, message: &str) {
    let drained: Vec<_> = {
        let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
        map.drain().collect()
    };
    for (_, tx) in drained {
        let _ = tx.send(Err(JsonRpcError {
            code,
            message: message.to_string(),
            data: None,
        }));
    }
}

fn format_timeout(dur: Duration) -> String {
    if dur.as_secs() == 0 {
        format!("{}ms", dur.as_millis())
    } else if dur.subsec_millis() == 0 {
        format!("{}s", dur.as_secs())
    } else {
        format!("{:.3}s", dur.as_secs_f64())
    }
}

pub struct RpcConnection {
    next_id: AtomicU64,
    write_tx: mpsc::UnboundedSender<String>,
    pending: PendingMap,
    notifications_tx: broadcast::Sender<IncomingNotification>,
    request_handler: Arc<Mutex<Option<IncomingRequestHandler>>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    child: Mutex<Option<Child>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl RpcConnection {
    pub fn spawn(
        bin: &Path,
        args: &[String],
        env_overrides: &[(String, String)],
    ) -> Result<Arc<Self>> {
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in env_overrides {
            cmd.env(k, v);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn {} {:?}", bin.display(), args))?;

        let stdin = child.stdin.take().context("missing child stdin")?;
        let stdout = child.stdout.take().context("missing child stdout")?;
        let stderr = child.stderr.take().context("missing child stderr")?;

        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
        let (notifications_tx, _) = broadcast::channel::<IncomingNotification>(4096);
        let pending: PendingMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let request_handler: Arc<Mutex<Option<IncomingRequestHandler>>> =
            Arc::new(Mutex::new(None));
        let stderr_tail: Arc<Mutex<VecDeque<String>>> =
            Arc::new(Mutex::new(VecDeque::with_capacity(64)));

        // Writer task
        let writer_task = tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(line) = write_rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.write_all(b"\n").await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        // Stderr capture task (redacts Bearer / Google OAuth / API-key tokens before storing or logging)
        let stderr_tail_clone = Arc::clone(&stderr_tail);
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf);
                        let line = line.trim_end_matches(['\r', '\n']);
                        let sanitized = redact_secrets(line);
                        debug!(target: "agy_acp_stderr", "{}", sanitized);
                        let mut q = stderr_tail_clone.lock().await;
                        if q.len() >= 64 {
                            q.pop_front();
                        }
                        q.push_back(sanitized);
                    }
                    Err(err) => {
                        debug!(target: "agy_acp_stderr", "stderr read error: {err}");
                        break;
                    }
                }
            }
        });

        // Stdout reader task
        let pending_reader = Arc::clone(&pending);
        let handler_reader = Arc::clone(&request_handler);
        let write_tx_reader = write_tx.clone();
        let notif_tx_reader = notifications_tx.clone();
        let stdout_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(err) => {
                        warn!("agy acp stdout read error: {err}");
                        break;
                    }
                }
                let line = String::from_utf8_lossy(&buf);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let msg: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(err) => {
                        warn!("ignoring non-JSON line from agy acp stdout: {err}");
                        continue;
                    }
                };
                let Value::Object(mut map) = msg else {
                    continue;
                };

                let method = match map.remove("method") {
                    Some(Value::String(s)) => Some(s),
                    _ => None,
                };
                let id_val = map.remove("id");

                match (method, id_val) {
                    (Some(method), Some(req_id)) => {
                        let params = map.remove("params").unwrap_or(Value::Null);
                        debug!(method = %method, id = %req_id, "ACP <- server request");
                        let handler_opt = handler_reader.lock().await.clone();
                        let wtx = write_tx_reader.clone();
                        tokio::spawn(async move {
                            let response = match handler_opt {
                                Some(handler) => match handler(method.clone(), params).await {
                                    Ok(result) => json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": result
                                    }),
                                    Err(err) => json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "error": err
                                    }),
                                },
                                None => json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "error": {
                                        "code": -32601,
                                        "message": format!("No client handler registered for {method}")
                                    }
                                }),
                            };
                            if let Ok(serialized) = serde_json::to_string(&response) {
                                let _ = wtx.send(serialized);
                            }
                        });
                    }
                    (Some(method), None) => {
                        let params = Arc::new(map.remove("params").unwrap_or(Value::Null));
                        debug!(
                            method = %method,
                            update = %params.pointer("/update/sessionUpdate").and_then(|v| v.as_str()).unwrap_or(""),
                            "ACP <- notification"
                        );
                        let _ = notif_tx_reader.send(IncomingNotification { method, params });
                    }
                    (None, Some(id)) => {
                        let Some(id_num) = id.as_u64() else {
                            continue;
                        };
                        let err_val = map.remove("error");
                        debug!(
                            id = id_num,
                            has_error = err_val.is_some(),
                            "ACP <- response"
                        );
                        let tx = pending_reader
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&id_num);
                        if let Some(tx) = tx {
                            if let Some(err_val) = err_val {
                                let err = JsonRpcError::deserialize(&err_val).unwrap_or_else(|_| {
                                    JsonRpcError {
                                        code: -32000,
                                        message: err_val.to_string(),
                                        data: None,
                                    }
                                });
                                let _ = tx.send(Err(err));
                            } else {
                                let res = map.remove("result").unwrap_or(Value::Null);
                                let _ = tx.send(Ok(res));
                            }
                        }
                    }
                    (None, None) => {}
                }
            }

            drain_pending(
                &pending_reader,
                -32099,
                "agy acp process exited unexpectedly",
            );
        });

        Ok(Arc::new(Self {
            next_id: AtomicU64::new(1),
            write_tx,
            pending,
            notifications_tx,
            request_handler,
            stderr_tail,
            child: Mutex::new(Some(child)),
            tasks: Mutex::new(vec![writer_task, stderr_task, stdout_task]),
        }))
    }

    pub async fn set_request_handler(&self, handler: IncomingRequestHandler) {
        let mut guard = self.request_handler.lock().await;
        *guard = Some(handler);
    }

    pub fn subscribe_notifications(&self) -> broadcast::Receiver<IncomingNotification> {
        self.notifications_tx.subscribe()
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.request_with_timeout(method, params, None).await
    }

    pub async fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let _guard = PendingGuard {
            pending: Arc::clone(&self.pending),
            id,
        };

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let line = serde_json::to_string(&payload)?;
        debug!(id = id, method = %method, bytes = line.len(), "ACP -> request");
        if self.write_tx.send(line).is_err() {
            anyhow::bail!("agy acp stdin closed while sending {method}");
        }

        let awaited = match timeout {
            Some(dur) => match tokio::time::timeout(dur, rx).await {
                Ok(res) => res,
                Err(_) => {
                    let stderr = self.recent_stderr().await;
                    let timeout_label = format_timeout(dur);
                    if stderr.is_empty() {
                        anyhow::bail!("ACP RPC timed out after {timeout_label} on {method}");
                    } else {
                        anyhow::bail!(
                            "ACP RPC timed out after {timeout_label} on {method}. Recent stderr:\n{stderr}"
                        );
                    }
                }
            },
            None => rx.await,
        };

        match awaited {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(rpc_err)) => {
                let stderr = self.recent_stderr().await;
                if stderr.is_empty() {
                    anyhow::bail!(
                        "ACP RPC error on {method} (code {}): {}",
                        rpc_err.code,
                        rpc_err.message
                    )
                } else {
                    anyhow::bail!(
                        "ACP RPC error on {method} (code {}): {}\nRecent agy stderr:\n{}",
                        rpc_err.code,
                        rpc_err.message,
                        stderr
                    )
                }
            }
            Err(_) => {
                let stderr = self.recent_stderr().await;
                if stderr.is_empty() {
                    anyhow::bail!("ACP RPC channel dropped while awaiting {method}")
                } else {
                    anyhow::bail!(
                        "ACP RPC channel dropped while awaiting {method}. Recent stderr:\n{stderr}"
                    )
                }
            }
        }
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        let line = serde_json::to_string(&payload)?;
        self.write_tx
            .send(line)
            .map_err(|_| anyhow::anyhow!("agy acp stdin closed while notifying {method}"))
    }

    pub async fn recent_stderr(&self) -> String {
        let q = self.stderr_tail.lock().await;
        q.iter().cloned().collect::<Vec<_>>().join("\n")
    }

    pub async fn is_alive(&self) -> bool {
        let mut guard = self.child.lock().await;
        match guard.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub async fn shutdown(&self) {
        let mut guard = self.child.lock().await;
        if let Some(mut child) = guard.take() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
        let mut tasks = self.tasks.lock().await;
        for handle in tasks.drain(..) {
            handle.abort();
        }
        drain_pending(&self.pending, -32000, "ACP connection shut down");
    }
}

impl Drop for RpcConnection {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.tasks.try_lock() {
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
        drain_pending(&self.pending, -32000, "ACP connection dropped");
    }
}

/// Redact Bearer tokens, Google OAuth access/refresh tokens (`ya29.*`, `1//*`), and Google API
/// keys (`AIza*`) from subprocess stderr before logging or surfacing in error messages.
pub fn redact_secrets(input: &str) -> String {
    let mut out = redact_bearer_tokens(input);
    for prefix in ["ya29.", "1//", "AIza"] {
        out = redact_prefixed_tokens(&out, prefix);
    }
    out
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'+' | b'=' | b'~')
}

fn redact_bearer_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while let Some(rel) = lower[i..].find("bearer ") {
        let start = i + rel;
        let token_start = start + "bearer ".len();
        let mut token_end = token_start;
        while token_end < bytes.len() && is_token_byte(bytes[token_end]) {
            token_end += 1;
        }
        if token_end > token_start {
            out.push_str(&input[i..start]);
            out.push_str(&input[start..token_start]);
            out.push_str("<redacted>");
            i = token_end;
        } else {
            out.push_str(&input[i..token_start]);
            i = token_start;
        }
    }
    out.push_str(&input[i..]);
    out
}

fn redact_prefixed_tokens(input: &str, prefix: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while let Some(rel) = input[i..].find(prefix) {
        let start = i + rel;
        let token_start = start + prefix.len();
        let mut token_end = token_start;
        while token_end < bytes.len() && is_token_byte(bytes[token_end]) {
            token_end += 1;
        }
        if token_end.saturating_sub(token_start) >= 8 {
            out.push_str(&input[i..token_start]);
            out.push_str("<redacted>");
            i = token_end;
        } else {
            out.push_str(&input[i..token_start]);
            i = token_start;
        }
    }
    out.push_str(&input[i..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_secrets_scrubs_bearer_oauth_and_api_key_tokens() {
        let line = "Authorization: Bearer abcdef1234567890 token=ya29.a0AfH6SM_secret12345 refresh=1//0gSecretRefreshToken99 key=AIzaSyDummyKey123456789";
        let scrubbed = redact_secrets(line);
        assert!(!scrubbed.contains("abcdef1234567890"));
        assert!(!scrubbed.contains("a0AfH6SM_secret12345"));
        assert!(!scrubbed.contains("0gSecretRefreshToken99"));
        assert!(!scrubbed.contains("SyDummyKey123456789"));
        assert!(scrubbed.contains("Bearer <redacted>"));
        assert!(scrubbed.contains("ya29.<redacted>"));
        assert!(scrubbed.contains("1//<redacted>"));
        assert!(scrubbed.contains("AIza<redacted>"));

        let clean = "INFO agy acp started on stdio";
        assert_eq!(redact_secrets(clean), clean);
    }

    #[test]
    fn pending_guard_removes_entry_on_drop() {
        let pending: PendingMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let (tx1, _rx1) = oneshot::channel();
        let (tx2, _rx2) = oneshot::channel();
        {
            let mut map = pending.lock().unwrap();
            map.insert(1, tx1);
            map.insert(2, tx2);
        }
        {
            let _guard = PendingGuard {
                pending: Arc::clone(&pending),
                id: 1,
            };
            assert!(pending.lock().unwrap().contains_key(&1));
        }
        let map = pending.lock().unwrap();
        assert!(!map.contains_key(&1));
        assert!(map.contains_key(&2));
    }
}
