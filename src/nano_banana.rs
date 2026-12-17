use crate::acp::client::{AcpClient, decode_update};
use crate::acp::protocol::{JsonRpcError, PermissionRequestParams, SessionUpdateEvent};
use crate::config::PluginConfig;
use crate::permissions::{
    is_nano_banana_subagent_call, permission_response_json, pick_allow_option, pick_deny_option,
};
use anyhow::{Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::oneshot;

const MAX_INLINE_IMAGE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageGenRequest {
    pub prompt: String,
    #[serde(default)]
    pub output_path: Option<String>,
    #[serde(default)]
    pub reference_images: Vec<String>,
    #[serde(default)]
    pub aspect_ratio: Option<String>,
    #[serde(default)]
    pub style: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineImage {
    pub path: String,
    pub mime_type: String,
    pub data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageGenResponse {
    pub saved_paths: Vec<String>,
    pub raw_text: String,
    pub images: Vec<InlineImage>,
}

pub async fn run_nano_banana(
    config: &PluginConfig,
    req: &ImageGenRequest,
) -> Result<ImageGenResponse> {
    let cwd = req
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let allowed_refs: Arc<HashSet<String>> = Arc::new(
        req.reference_images
            .iter()
            .map(|p| resolve_path(&cwd, p).display().to_string())
            .collect(),
    );

    let handler: crate::acp::rpc::IncomingRequestHandler = Arc::new(move |method, params| {
        let allowed_refs = Arc::clone(&allowed_refs);
        Box::pin(async move {
            if method != "session/request_permission" {
                return Err(JsonRpcError {
                    code: -32601,
                    message: format!("Unsupported client method in image runner: {method}"),
                    data: None,
                });
            }
            let parsed: PermissionRequestParams =
                serde_json::from_value(params).map_err(|e| JsonRpcError {
                    code: -32602,
                    message: format!("Invalid permission request: {e}"),
                    data: None,
                })?;

            let allow_id = pick_allow_option(&parsed.options);
            let deny_id = pick_deny_option(&parsed.options);

            let permitted = if is_nano_banana_subagent_call(&parsed.tool_call) {
                true
            } else if parsed.tool_call.name == "read_file" {
                let target = parsed
                    .tool_call
                    .args
                    .get("Path")
                    .or_else(|| parsed.tool_call.args.get("path"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                allowed_refs.contains(target)
            } else {
                false
            };

            if permitted {
                Ok(permission_response_json(&allow_id))
            } else {
                Ok(permission_response_json(&deny_id))
            }
        })
    });

    let client = AcpClient::connect(config, Some(handler)).await?;
    let res = execute_image_session(&client, config, req, &cwd).await;
    client.shutdown().await;
    res
}

async fn execute_image_session(
    client: &Arc<AcpClient>,
    config: &PluginConfig,
    req: &ImageGenRequest,
    cwd: &Path,
) -> Result<ImageGenResponse> {
    let sys_append = "You are acting purely as an image-generation dispatcher. \
Immediately invoke `invoke_subagent` with TypeName=\"image-generator\" and Role=\"Image Generator\". \
Do not run shell commands or edit files. After the subagent completes, reply with the exact absolute file path(s) of the generated image(s), one per line.";

    let session = client.session_new(cwd, vec![], Some(sys_append)).await?;
    let sid = session.session_id.clone();

    let _ = client
        .session_set_config_option(&sid, "model", &config.image_model)
        .await;
    let _ = client
        .session_set_config_option(&sid, "thought_level", &config.image_effort)
        .await;

    let mut brief = format!(
        "Generate an image using the `image-generator` subagent (Nano Banana).\n\nPrompt:\n{}",
        req.prompt.trim()
    );
    if let Some(ref ar) = req.aspect_ratio {
        if !ar.trim().is_empty() {
            brief.push_str(&format!("\nAspect ratio: {}", ar.trim()));
        }
    }
    if let Some(ref style) = req.style {
        if !style.trim().is_empty() {
            brief.push_str(&format!("\nStyle direction: {}", style.trim()));
        }
    }
    if !req.reference_images.is_empty() {
        brief.push_str("\nReference image paths:\n");
        for img in &req.reference_images {
            let abs = resolve_path(cwd, img);
            brief.push_str(&format!("- {}\n", abs.display()));
        }
    }
    brief.push_str("\nReturn every saved absolute file path returned by image-generator verbatim.");

    let mut sub = client.subscribe_updates();
    let sid_for_task = sid.clone();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let collector = tokio::spawn(async move {
        let mut message_text = String::new();
        let mut tool_blobs = Vec::<String>::new();
        loop {
            tokio::select! {
                _ = &mut stop_rx => {
                    // Drain any already-queued notifications before exiting
                    while let Ok(notif) = sub.try_recv() {
                        collect_event(notif, &sid_for_task, &mut message_text, &mut tool_blobs);
                    }
                    break;
                }
                recv = sub.recv() => {
                    match recv {
                        Ok(notif) => collect_event(notif, &sid_for_task, &mut message_text, &mut tool_blobs),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        (message_text, tool_blobs)
    });

    let prompt_result = client
        .session_prompt(&sid, vec![json!({ "type": "text", "text": brief })])
        .await;

    let _ = client.session_close(&sid).await;
    let _ = stop_tx.send(());
    let (message_text, tool_blobs) = collector.await.unwrap_or_default();

    // Propagate prompt errors after cleaning up session & collector
    prompt_result?;

    let mut combined_search = message_text.clone();
    for blob in &tool_blobs {
        combined_search.push('\n');
        combined_search.push_str(blob);
    }

    let mut found_paths = extract_existing_image_paths(&combined_search);

    // If caller requested a specific output_path, copy the primary generated image there.
    let mut saved_paths = Vec::new();
    if let Some(ref desired_out) = req.output_path {
        if !desired_out.trim().is_empty() && !found_paths.is_empty() {
            let dst = resolve_path(cwd, desired_out.trim());
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create output directory {}", parent.display())
                })?;
            }
            std::fs::copy(&found_paths[0], &dst).with_context(|| {
                format!(
                    "failed to copy generated image {} -> {}",
                    found_paths[0].display(),
                    dst.display()
                )
            })?;
            saved_paths.push(dst);
            for extra in found_paths.drain(1..) {
                saved_paths.push(extra);
            }
        } else {
            saved_paths = found_paths;
        }
    } else {
        saved_paths = found_paths;
    }

    let mut inline_images = Vec::new();
    for p in &saved_paths {
        if let Ok(bytes) = std::fs::read(p) {
            if bytes.len() <= MAX_INLINE_IMAGE_BYTES {
                let mime_type = sniff_image_mime(&bytes, p).to_string();
                let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                inline_images.push(InlineImage {
                    path: p.display().to_string(),
                    mime_type,
                    data,
                });
            }
        }
    }

    Ok(ImageGenResponse {
        saved_paths: saved_paths
            .into_iter()
            .map(|p| p.display().to_string())
            .collect(),
        raw_text: message_text.trim().to_string(),
        images: inline_images,
    })
}

fn collect_event(
    notif: crate::acp::rpc::IncomingNotification,
    target_sid: &str,
    message_text: &mut String,
    tool_blobs: &mut Vec<String>,
) {
    let Some(ev) = decode_update(&notif) else {
        return;
    };
    match ev {
        SessionUpdateEvent::AgentMessageChunk { session_id, text } if session_id == target_sid => {
            message_text.push_str(&text);
        }
        SessionUpdateEvent::ToolCallUpdate { session_id, info } if session_id == target_sid => {
            if let Some(raw) = info.raw_output {
                tool_blobs.push(raw.to_string());
            }
            if let Some(content) = info.content {
                tool_blobs.push(content.to_string());
            }
        }
        _ => {}
    }
}

fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() { p } else { cwd.join(p) }
}

fn sniff_image_mime(bytes: &[u8], path: &Path) -> &'static str {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "image/jpeg";
    }
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return "image/png";
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp";
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif";
    }
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => "image/png",
    }
}

/// Extract absolute paths to existing image files from free-form text/JSON.
pub fn extract_existing_image_paths(text: &str) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let mut seen = HashSet::new();

    for token in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';'
            )
    }) {
        let cleaned = token
            .trim_start_matches("file://")
            .trim_end_matches(|c: char| matches!(c, '.' | ':' | '\\'));
        if !cleaned.starts_with('/') {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        let is_img = lower.ends_with(".png")
            || lower.ends_with(".jpg")
            || lower.ends_with(".jpeg")
            || lower.ends_with(".webp");
        if !is_img {
            continue;
        }
        let p = PathBuf::from(cleaned);
        if p.is_file() && seen.insert(p.clone()) {
            results.push(p);
        }
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_existing_image_paths_from_markdown_and_json() {
        let tmp = std::env::temp_dir().join(format!("agyrs_nb_test_{}.png", uuid::Uuid::new_v4()));
        std::fs::write(&tmp, b"fake-png").unwrap();
        let blob = format!(
            "Generated image saved to `{}` and {{\"path\":\"file://{}\"}}",
            tmp.display(),
            tmp.display()
        );
        let found = extract_existing_image_paths(&blob);
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0], tmp);
    }
}
