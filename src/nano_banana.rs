use crate::acp::client::{AcpBackend, PermissionHandler, StdioAcpBackend};
use crate::accounts::classify_failover_error;
use crate::acp::protocol::SessionUpdateEvent;
use crate::config::{GuardProfile, PluginConfig};
use crate::permissions::{PermissionPolicy, decision_to_outcome_no_prompt};
use anyhow::{Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::watch;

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
    cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<ImageGenResponse> {
    let cwd = req
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let allowed_refs: HashSet<PathBuf> = req
        .reference_images
        .iter()
        .map(|p| resolve_path(&cwd, p))
        .collect();

    let policy = Arc::new(PermissionPolicy::ImageRunner { allowed_refs });
    let perm_handler: PermissionHandler = Arc::new(move |params| {
        let policy = Arc::clone(&policy);
        Box::pin(async move { decision_to_outcome_no_prompt(policy.evaluate(&params)) })
    });

    // Build ordered candidate accounts starting with the active account.
    let mut cfg_norm = config.clone();
    cfg_norm.normalize_accounts();
    let enabled: Vec<_> = cfg_norm
        .accounts
        .iter()
        .filter(|a| !a.disabled)
        .cloned()
        .collect();
    let start_idx = enabled
        .iter()
        .position(|a| a.id == cfg_norm.active_account)
        .unwrap_or(0);
    let ordered: Vec<_> = if cfg_norm.auto_failover && enabled.len() > 1 {
        (0..enabled.len())
            .map(|offset| enabled[(start_idx + offset) % enabled.len()].clone())
            .collect()
    } else {
        vec![cfg_norm.active_account_profile()]
    };

    let mut errors: Vec<String> = Vec::new();
    for (idx, account) in ordered.iter().enumerate() {
        let mut connect_cancel_rx = cancel_rx.clone();
        let connect_res = tokio::select! {
            biased;

            _ = wait_for_cancel(&mut connect_cancel_rx) => {
                return Err(anyhow::anyhow!("Image generation aborted"));
            }

            res = StdioAcpBackend::connect_for_account(
                &cfg_norm,
                account,
                GuardProfile::ImageRunner,
                Some(Arc::clone(&perm_handler)),
            ) => res,
        };

        let backend = match connect_res {
            Ok(b) => b,
            Err(err) => {
                let cancelled = cancel_rx.as_ref().is_some_and(|rx| *rx.borrow());
                let msg = format!("{err:#}");
                if !cancelled
                    && idx + 1 < ordered.len()
                    && classify_failover_error(&msg).is_some()
                {
                    errors.push(format!("{}: {msg}", account.id));
                    continue;
                }
                if !cancelled && !errors.is_empty() {
                    errors.push(format!("{}: {msg}", account.id));
                    anyhow::bail!(
                        "All {} Antigravity accounts failed image generation: {}",
                        errors.len(),
                        errors.join(" | ")
                    );
                }
                return Err(err);
            }
        };

        let res = execute_image_session(
            backend.as_ref(),
            &cfg_norm,
            req,
            &cwd,
            cancel_rx.clone(),
        )
        .await;
        backend.shutdown().await;

        match res {
            Ok(ok) => return Ok(ok),
            Err(err) => {
                let cancelled = cancel_rx.as_ref().is_some_and(|rx| *rx.borrow());
                let msg = format!("{err:#}");
                if !cancelled
                    && idx + 1 < ordered.len()
                    && classify_failover_error(&msg).is_some()
                {
                    errors.push(format!("{}: {msg}", account.id));
                    continue;
                }
                if !cancelled && !errors.is_empty() {
                    errors.push(format!("{}: {msg}", account.id));
                    anyhow::bail!(
                        "All {} Antigravity accounts failed image generation: {}",
                        errors.len(),
                        errors.join(" | ")
                    );
                }
                return Err(err);
            }
        }
    }

    anyhow::bail!(
        "All {} Antigravity accounts failed image generation: {}",
        errors.len(),
        errors.join(" | ")
    )
}

async fn execute_image_session(
    backend: &dyn AcpBackend,
    config: &PluginConfig,
    req: &ImageGenRequest,
    cwd: &Path,
    mut cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<ImageGenResponse> {
    let sys_append = "You are acting purely as an image-generation dispatcher. \
Immediately invoke `invoke_subagent` with TypeName=\"image-generator\" and Role=\"Image Generator\". \
Do not run shell commands or edit files. After the subagent completes, reply with the exact absolute file path(s) of the generated image(s), one per line.";

    let session = backend.session_new(cwd, vec![], Some(sys_append)).await?;
    let sid = session.session_id.clone();

    if let Err(err) = backend
        .session_set_config_option(&sid, "model", &config.image_model)
        .await
    {
        tracing::warn!(
            session_id = %sid,
            model = %config.image_model,
            "failed to set image session model option: {err:#}"
        );
    }
    if let Err(err) = backend
        .session_set_config_option(&sid, "thought_level", &config.image_effort)
        .await
    {
        tracing::warn!(
            session_id = %sid,
            thought_level = %config.image_effort,
            "failed to set image session thought_level option: {err:#}"
        );
    }

    let mut brief = format!(
        "Generate an image using the `image-generator` subagent (Nano Banana).\n\nPrompt:\n{}",
        req.prompt.trim()
    );
    if let Some(ref ar) = req.aspect_ratio
        && !ar.trim().is_empty() {
            brief.push_str(&format!("\nAspect ratio: {}", ar.trim()));
        }
    if let Some(ref style) = req.style
        && !style.trim().is_empty() {
            brief.push_str(&format!("\nStyle direction: {}", style.trim()));
        }
    if !req.reference_images.is_empty() {
        brief.push_str("\nReference image paths:\n");
        for img in &req.reference_images {
            let abs = resolve_path(cwd, img);
            brief.push_str(&format!("- {}\n", abs.display()));
        }
    }
    brief.push_str("\nReturn every saved absolute file path returned by image-generator verbatim.");

    let mut stream = backend.start_prompt(sid.clone(), vec![json!({ "type": "text", "text": brief })]);
    let mut message_text = String::new();
    let mut tool_blobs = Vec::<String>::new();
    let mut updates_closed = false;

    let prompt_outcome: Result<()> = loop {
        tokio::select! {
            biased;

            _ = wait_for_cancel(&mut cancel_rx) => {
                let _ = backend.session_cancel(&sid);
                break Err(anyhow::anyhow!("Image generation aborted"));
            }

            maybe_ev = stream.updates_rx.recv(), if !updates_closed => {
                match maybe_ev {
                    Some(ev) => collect_event(ev, &mut message_text, &mut tool_blobs),
                    None => updates_closed = true,
                }
            }

            done_res = &mut stream.done_rx => {
                while let Ok(ev) = stream.updates_rx.try_recv() {
                    collect_event(ev, &mut message_text, &mut tool_blobs);
                }
                break match done_res {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(e)) => Err(anyhow::anyhow!("{e}")),
                    Err(_) => Err(anyhow::anyhow!("ACP image prompt worker terminated unexpectedly")),
                };
            }
        }
    };

    let _ = backend.session_close(&sid).await;
    prompt_outcome?;

    let mut combined_search = message_text.clone();
    for blob in &tool_blobs {
        combined_search.push('\n');
        combined_search.push_str(blob);
    }

    let mut found_paths = extract_existing_image_paths(&combined_search);

    let mut saved_paths = Vec::new();
    if let Some(ref desired_out) = req.output_path {
        if !desired_out.trim().is_empty() && !found_paths.is_empty() {
            let dst = resolve_path(cwd, desired_out.trim());
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create output directory {}", parent.display())
                })?;
            }
            if !same_existing_file(&found_paths[0], &dst) {
                std::fs::copy(&found_paths[0], &dst).with_context(|| {
                    format!(
                        "failed to copy generated image {} -> {}",
                        found_paths[0].display(),
                        dst.display()
                    )
                })?;
            }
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
        if let Ok(bytes) = std::fs::read(p)
            && bytes.len() <= MAX_INLINE_IMAGE_BYTES {
                let mime_type = sniff_image_mime(&bytes, p).to_string();
                let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                inline_images.push(InlineImage {
                    path: p.display().to_string(),
                    mime_type,
                    data,
                });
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

async fn wait_for_cancel(cancel_rx: &mut Option<watch::Receiver<bool>>) {
    match cancel_rx.as_mut() {
        Some(rx) => {
            if *rx.borrow() {
                return;
            }
            while rx.changed().await.is_ok() {
                if *rx.borrow() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        }
        None => std::future::pending::<()>().await,
    }
}

fn same_existing_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn collect_event(ev: SessionUpdateEvent, message_text: &mut String, tool_blobs: &mut Vec<String>) {
    match ev {
        SessionUpdateEvent::AgentMessageChunk { text, .. } => {
            message_text.push_str(&text);
        }
        SessionUpdateEvent::ToolCallUpdate { info, .. } => {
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

fn is_image_ext(path_str: &str) -> bool {
    let lower = path_str.to_ascii_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".gif")
}

fn looks_like_abs_path(s: &str) -> bool {
    if s.starts_with('/') {
        return true;
    }
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// Extract absolute paths to existing image files from free-form text, markdown, or JSON
/// (including paths containing spaces when delimited by quotes, backticks, or newlines).
pub fn extract_existing_image_paths(text: &str) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let mut seen = HashSet::new();

    let mut try_candidate = |raw: &str| {
        let cleaned = raw
            .trim()
            .trim_start_matches("file://")
            .trim_end_matches(['.', ':', '\\']);
        if !looks_like_abs_path(cleaned) || !is_image_ext(cleaned) {
            return;
        }
        let p = PathBuf::from(cleaned);
        if p.is_file() && seen.insert(p.clone()) {
            results.push(p);
        }
    };

    // 1. Delimited segments (handles paths with spaces inside quotes, backticks, parens, or lines)
    for seg in text.split(|c: char| {
        matches!(
            c,
            '\n' | '\r' | '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';'
        )
    }) {
        let trimmed = seg.trim().trim_start_matches("- ").trim();
        try_candidate(trimmed);
    }

    // 2. Whitespace tokens fallback for inline prose
    for token in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';'
            )
    }) {
        try_candidate(token);
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_existing_image_paths_including_spaces_and_gif() {
        let dir = std::env::temp_dir().join(format!("agyrs nb test {}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let p1 = dir.join("my hero image.png");
        let p2 = dir.join("anim.gif");
        std::fs::write(&p1, b"fake-png").unwrap();
        std::fs::write(&p2, b"GIF89a").unwrap();

        let blob = format!(
            "Generated image saved to `{}` and {{\"path\":\"file://{}\"}}",
            p1.display(),
            p2.display()
        );
        let found = extract_existing_image_paths(&blob);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0], p1);
        assert_eq!(found[1], p2);
    }

    #[tokio::test]
    async fn wait_for_cancel_resolves_immediately_and_on_signal() {
        let (tx, rx) = watch::channel(true);
        let mut opt = Some(rx);
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            wait_for_cancel(&mut opt),
        )
        .await
        .expect("already-cancelled receiver should resolve immediately");
        drop(tx);

        let (tx2, rx2) = watch::channel(false);
        let mut opt2 = Some(rx2);
        let waiter = tokio::spawn(async move {
            wait_for_cancel(&mut opt2).await;
        });
        tx2.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_millis(100), waiter)
            .await
            .expect("signalled receiver should resolve")
            .unwrap();
    }
}
