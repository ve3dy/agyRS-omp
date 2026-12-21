use crate::accounts::{
    AccountHealthTracker, AccountProfile, classify_failover_error, classify_inline_acp_error_chunk,
    is_acp_transport_loss_error,
};
use crate::acp::client::{AcpBackend, PermissionHandler, StdioAcpBackend};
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
use std::time::Instant;
use tokio::sync::{Mutex, watch};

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
    run_nano_banana_with_health(config, req, cancel_rx, None).await
}

pub async fn run_nano_banana_with_health(
    config: &PluginConfig,
    req: &ImageGenRequest,
    cancel_rx: Option<watch::Receiver<bool>>,
    health: Option<&Mutex<AccountHealthTracker>>,
) -> Result<ImageGenResponse> {
    run_nano_banana_with_connector(config, req, cancel_rx, health, |cfg, account, perm| async move {
        let backend = StdioAcpBackend::connect_for_account(
            &cfg,
            &account,
            GuardProfile::ImageRunner,
            Some(perm),
        )
        .await?;
        Ok(backend as Arc<dyn AcpBackend>)
    })
    .await
}

async fn run_nano_banana_with_connector<F, Fut>(
    config: &PluginConfig,
    req: &ImageGenRequest,
    cancel_rx: Option<watch::Receiver<bool>>,
    health: Option<&Mutex<AccountHealthTracker>>,
    connector: F,
) -> Result<ImageGenResponse>
where
    F: Fn(PluginConfig, AccountProfile, PermissionHandler) -> Fut,
    Fut: Future<Output = Result<Arc<dyn AcpBackend>>>,
{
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

    let policy = Arc::new(PermissionPolicy::ImageRunner {
        allowed_refs: allowed_refs.clone(),
    });
    let perm_handler: PermissionHandler = Arc::new(move |params| {
        let policy = Arc::clone(&policy);
        Box::pin(async move { decision_to_outcome_no_prompt(policy.evaluate(&params)) })
    });

    let mut cfg_norm = config.clone();
    cfg_norm.normalize_accounts();

    let mut tried: HashSet<String> = HashSet::new();
    let mut errors: Vec<String> = Vec::new();
    let mut transport_retried = false;
    let mut current = pick_initial_candidate(&cfg_norm, health).await;

    loop {
        tried.insert(current.id.clone());

        let attempt_res = attempt_image_on_account(
            &connector,
            &cfg_norm,
            &current,
            Arc::clone(&perm_handler),
            req,
            &cwd,
            &allowed_refs,
            cancel_rx.clone(),
        )
        .await;

        match attempt_res {
            Ok(ok) => {
                if let Some(h) = health {
                    h.lock().await.record_success(&current.id);
                }
                return Ok(ok);
            }
            Err(err) => {
                let cancelled = cancel_rx.as_ref().is_some_and(|rx| *rx.borrow());
                if cancelled {
                    return Err(err);
                }

                let msg = format!("{err:#}");
                let failover_reason = classify_failover_error(&msg);
                if let Some(reason) = failover_reason {
                    if let Some(h) = health {
                        h.lock().await.record_failure(
                            &current.id,
                            reason,
                            &msg,
                            cfg_norm.failover_cooldown_secs,
                            Instant::now(),
                        );
                    }
                    if let Some(next_account) =
                        pick_next_image_candidate(&cfg_norm, &current.id, &tried, health).await
                    {
                        errors.push(format!("{}: {msg}", current.id));
                        current = next_account;
                        continue;
                    }
                } else if !transport_retried && is_acp_transport_loss_error(&msg) {
                    transport_retried = true;
                    tracing::warn!(
                        account = %current.id,
                        "ACP image process exited unexpectedly; retrying once on fresh process: {msg}"
                    );
                    continue;
                }

                if !errors.is_empty() {
                    errors.push(format!("{}: {msg}", current.id));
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
}

#[allow(clippy::too_many_arguments)]
async fn attempt_image_on_account<F, Fut>(
    connector: &F,
    cfg: &PluginConfig,
    account: &AccountProfile,
    perm_handler: PermissionHandler,
    req: &ImageGenRequest,
    cwd: &Path,
    allowed_refs: &HashSet<PathBuf>,
    cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<ImageGenResponse>
where
    F: Fn(PluginConfig, AccountProfile, PermissionHandler) -> Fut,
    Fut: Future<Output = Result<Arc<dyn AcpBackend>>>,
{
    let mut connect_cancel_rx = cancel_rx.clone();
    let backend = tokio::select! {
        biased;

        _ = wait_for_cancel(&mut connect_cancel_rx) => {
            return Err(anyhow::anyhow!("Image generation aborted"));
        }

        res = connector(cfg.clone(), account.clone(), perm_handler) => res?,
    };

    let res = execute_image_session(backend.as_ref(), cfg, req, cwd, allowed_refs, cancel_rx).await;
    backend.shutdown().await;
    res
}

async fn pick_initial_candidate(
    cfg: &PluginConfig,
    health: Option<&Mutex<AccountHealthTracker>>,
) -> AccountProfile {
    let active = cfg.active_account_profile();
    let enabled_count = cfg.accounts.iter().filter(|a| !a.disabled).count();
    if !cfg.auto_failover || enabled_count <= 1 {
        return active;
    }

    if let Some(h) = health {
        let now = Instant::now();
        let tracker = h.lock().await;
        if !active.disabled && tracker.cooldown_remaining_secs(&active.id, now) == 0 {
            return active;
        }
        let empty = HashSet::new();
        if let Some(next_id) = tracker.pick_next_candidate(&cfg.accounts, &active.id, &empty, now)
            && let Some(profile) = cfg.find_account(&next_id)
        {
            return profile.clone();
        }
    }

    active
}

async fn pick_next_image_candidate(
    cfg: &PluginConfig,
    current_id: &str,
    tried: &HashSet<String>,
    health: Option<&Mutex<AccountHealthTracker>>,
) -> Option<AccountProfile> {
    let enabled: Vec<&AccountProfile> = cfg.accounts.iter().filter(|a| !a.disabled).collect();
    if !cfg.auto_failover || enabled.len() <= 1 {
        return None;
    }

    if let Some(h) = health {
        let tracker = h.lock().await;
        let next_id = tracker.pick_next_candidate(&cfg.accounts, current_id, tried, Instant::now())?;
        return cfg.find_account(&next_id).cloned();
    }

    let start_idx = enabled
        .iter()
        .position(|a| a.id == current_id)
        .map(|idx| (idx + 1) % enabled.len())
        .unwrap_or(0);
    (0..enabled.len())
        .map(|offset| enabled[(start_idx + offset) % enabled.len()])
        .find(|a| !tried.contains(&a.id))
        .cloned()
}

async fn execute_image_session(
    backend: &dyn AcpBackend,
    config: &PluginConfig,
    req: &ImageGenRequest,
    cwd: &Path,
    allowed_refs: &HashSet<PathBuf>,
    mut cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<ImageGenResponse> {
    let sys_append = "You are acting purely as an image-generation dispatcher. \
Immediately invoke `invoke_subagent` with TypeName=\"image-generator\" and Role=\"Image Generator\". \
Do not run shell commands or edit files. After the subagent completes, reply with the exact absolute file path(s) of the generated image(s), one per line.";

    let session = tokio::select! {
        biased;

        _ = wait_for_cancel(&mut cancel_rx) => {
            return Err(anyhow::anyhow!("Image generation aborted"));
        }

        res = backend.session_new(cwd, vec![], Some(sys_append)) => res?,
    };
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

    if prompt_outcome.is_ok() {
        let _ = backend.session_close(&sid).await;
    }
    prompt_outcome?;

    let mut combined_search = message_text.clone();
    for blob in &tool_blobs {
        combined_search.push('\n');
        combined_search.push_str(blob);
    }

    // Exclude input reference images so editing flows never mistake a echoed/read input file for
    // the newly generated image (or suppress inline-error failover when generation fails).
    let mut found_paths: Vec<PathBuf> = extract_existing_image_paths(&combined_search)
        .into_iter()
        .filter(|p| !allowed_refs.iter().any(|ref_p| same_existing_file(p, ref_p)))
        .collect();
    if found_paths.is_empty()
        && let Some(inline_err) = classify_inline_acp_error_chunk(&message_text)
    {
        anyhow::bail!("{}", inline_err.message);
    }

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
        Some(rx) => crate::acp::client::wait_for_cancel(rx).await,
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

fn collect_json_strings(val: &serde_json::Value, out: &mut Vec<String>) {
    match val {
        serde_json::Value::String(s) => {
            if !s.is_empty() {
                out.push(s.clone());
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_json_strings(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values() {
                collect_json_strings(v, out);
            }
        }
        _ => {}
    }
}

fn collect_event(ev: SessionUpdateEvent, message_text: &mut String, tool_blobs: &mut Vec<String>) {
    match ev {
        SessionUpdateEvent::AgentMessageChunk { text, .. } => {
            message_text.push_str(&text);
        }
        SessionUpdateEvent::ToolCallUpdate { info, .. } => {
            if let Some(raw) = info.raw_output {
                collect_json_strings(&raw, tool_blobs);
            }
            if let Some(content) = info.content {
                collect_json_strings(&content, tool_blobs);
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

fn strip_file_uri_prefix(raw: &str) -> &str {
    let rest = raw.strip_prefix("file://").unwrap_or(raw);
    // Normalize Windows `file:///C:/...` URIs (whose leading `/` before drive letter fails `is_file`).
    let bytes = rest.as_bytes();
    if bytes.len() >= 4
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes[3] == b'/' || bytes[3] == b'\\')
    {
        &rest[1..]
    } else {
        rest
    }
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
        let cleaned = strip_file_uri_prefix(raw.trim()).trim_end_matches(['.', ':', '\\']);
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

    struct FakeImageBackend {
        init: crate::acp::protocol::InitializeResult,
        reply_text: Result<String, String>,
    }

    impl FakeImageBackend {
        fn new(reply_text: Result<String, String>) -> Arc<Self> {
            Arc::new(Self {
                init: crate::acp::protocol::InitializeResult {
                    protocol_version: 1,
                    agent_info: Some(crate::acp::protocol::AgentInfo {
                        name: "fake-agy".to_string(),
                        version: "0.0.1".to_string(),
                    }),
                    agent_capabilities: serde_json::Value::Null,
                    auth_methods: vec![],
                },
                reply_text,
            })
        }
    }

    impl AcpBackend for FakeImageBackend {
        fn init_info(&self) -> &crate::acp::protocol::InitializeResult {
            &self.init
        }

        fn is_alive(&self) -> crate::acp::client::BoxFuture<'_, bool> {
            Box::pin(async { true })
        }

        fn session_new<'a>(
            &'a self,
            _cwd: &'a Path,
            _mcp_servers: Vec<crate::acp::protocol::McpHttpServer>,
            _system_prompt_append: Option<&'a str>,
        ) -> crate::acp::client::BoxFuture<'a, Result<crate::acp::protocol::SessionNewResult>>
        {
            Box::pin(async {
                Ok(crate::acp::protocol::SessionNewResult {
                    session_id: "img-sess-1".to_string(),
                    config_options: vec![],
                    models: None,
                    modes: None,
                    meta: None,
                })
            })
        }

        fn session_set_config_option<'a>(
            &'a self,
            _session_id: &'a str,
            _config_id: &'a str,
            _value: &'a str,
        ) -> crate::acp::client::BoxFuture<'a, Result<Vec<crate::acp::protocol::ConfigOption>>>
        {
            Box::pin(async { Ok(vec![]) })
        }

        fn start_prompt(
            &self,
            session_id: String,
            _prompt: Vec<serde_json::Value>,
        ) -> crate::acp::client::PromptStream {
            let (updates_tx, updates_rx) = tokio::sync::mpsc::unbounded_channel();
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            let reply = self.reply_text.clone();
            let worker = tokio::spawn(async move {
                match reply {
                    Ok(text) => {
                        let _ = updates_tx.send(SessionUpdateEvent::AgentMessageChunk {
                            session_id,
                            text,
                        });
                        let _ = done_tx.send(Ok(crate::acp::protocol::PromptResult {
                            stop_reason: "end_turn".to_string(),
                            usage: None,
                            meta: None,
                        }));
                    }
                    Err(msg) => {
                        let _ = done_tx.send(Err(msg));
                    }
                }
            });
            crate::acp::client::PromptStream::from_channels(updates_rx, done_rx, Some(worker))
        }

        fn session_cancel(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }

        fn session_close<'a>(
            &'a self,
            _session_id: &'a str,
        ) -> crate::acp::client::BoxFuture<'a, Result<()>> {
            Box::pin(async { Ok(()) })
        }

        fn authenticate<'a>(
            &'a self,
            _method_id: &'a str,
        ) -> crate::acp::client::BoxFuture<'a, Result<serde_json::Value>> {
            Box::pin(async { Ok(json!({})) })
        }

        fn logout(&self) -> crate::acp::client::BoxFuture<'_, Result<serde_json::Value>> {
            Box::pin(async { Ok(json!({})) })
        }

        fn shutdown(&self) -> crate::acp::client::BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    fn two_account_config() -> PluginConfig {
        let mut cfg = PluginConfig {
            auto_failover: true,
            failover_cooldown_secs: 60,
            ..PluginConfig::default()
        };
        cfg.add_account("backup").unwrap();
        cfg
    }

    fn simple_image_req(cwd: &Path) -> ImageGenRequest {
        ImageGenRequest {
            prompt: "a red apple".to_string(),
            output_path: None,
            reference_images: vec![],
            aspect_ratio: None,
            style: None,
            cwd: Some(cwd.display().to_string()),
        }
    }

    #[tokio::test]
    async fn shared_health_tracker_skips_cooled_down_account_first() {
        let dir = std::env::temp_dir().join(format!("agyrs-nb-cd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("out.png");
        std::fs::write(&img, b"\x89PNG\r\n\x1a\nfake").unwrap();

        let cfg = two_account_config();
        let health = Mutex::new(AccountHealthTracker::default());
        health.lock().await.record_failure(
            "default",
            crate::accounts::FailoverReason::QuotaOrRateLimit,
            "429 RESOURCE_EXHAUSTED",
            60,
            Instant::now(),
        );

        let attempted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let attempted_clone = Arc::clone(&attempted);
        let img_str = img.display().to_string();

        let res = run_nano_banana_with_connector(
            &cfg,
            &simple_image_req(&dir),
            None,
            Some(&health),
            move |_cfg, acct, _perm| {
                let attempted = Arc::clone(&attempted_clone);
                let img_str = img_str.clone();
                async move {
                    attempted.lock().unwrap().push(acct.id.clone());
                    Ok(FakeImageBackend::new(Ok(img_str)) as Arc<dyn AcpBackend>)
                }
            },
        )
        .await
        .expect("should succeed on healthy backup account");

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(*attempted.lock().unwrap(), vec!["backup".to_string()]);
        assert_eq!(res.saved_paths, vec![img.display().to_string()]);
    }

    #[tokio::test]
    async fn failover_records_cooldown_and_succeeds_on_next_account() {
        let dir = std::env::temp_dir().join(format!("agyrs-nb-fo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("ok.png");
        std::fs::write(&img, b"\x89PNG\r\n\x1a\nfake").unwrap();

        let cfg = two_account_config();
        let health = Mutex::new(AccountHealthTracker::default());
        let attempted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let attempted_clone = Arc::clone(&attempted);
        let img_str = img.display().to_string();

        let res = run_nano_banana_with_connector(
            &cfg,
            &simple_image_req(&dir),
            None,
            Some(&health),
            move |_cfg, acct, _perm| {
                let attempted = Arc::clone(&attempted_clone);
                let img_str = img_str.clone();
                async move {
                    attempted.lock().unwrap().push(acct.id.clone());
                    if acct.id == "default" {
                        Ok(FakeImageBackend::new(Err(
                            "429 RESOURCE_EXHAUSTED quota exceeded".to_string(),
                        )) as Arc<dyn AcpBackend>)
                    } else {
                        Ok(FakeImageBackend::new(Ok(img_str)) as Arc<dyn AcpBackend>)
                    }
                }
            },
        )
        .await
        .expect("should fail over to backup account");

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            *attempted.lock().unwrap(),
            vec!["default".to_string(), "backup".to_string()]
        );
        assert_eq!(res.saved_paths, vec![img.display().to_string()]);

        let tracker = health.lock().await;
        assert!(
            tracker.cooldown_remaining_secs("default", Instant::now()) > 0,
            "failed default account should be placed in cooldown"
        );
        assert_eq!(
            tracker.cooldown_remaining_secs("backup", Instant::now()),
            0,
            "succeeded backup account should be healthy"
        );
    }

    #[tokio::test]
    async fn transient_acp_process_exit_retries_once_and_succeeds() {
        let dir = std::env::temp_dir().join(format!("agyrs-nb-crash-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("recovered.png");
        std::fs::write(&img, b"\x89PNG\r\n\x1a\nfake").unwrap();

        let cfg = PluginConfig::default();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_c = Arc::clone(&attempts);
        let img_str = img.display().to_string();

        let res = run_nano_banana_with_connector(
            &cfg,
            &simple_image_req(&dir),
            None,
            None,
            move |_cfg, _acct, _perm| {
                let n = attempts_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let img_str = img_str.clone();
                async move {
                    if n == 0 {
                        Ok(FakeImageBackend::new(Err(
                            "ACP RPC error on session/prompt (code -32099): agy acp process exited unexpectedly"
                                .to_string(),
                        )) as Arc<dyn AcpBackend>)
                    } else {
                        Ok(FakeImageBackend::new(Ok(img_str)) as Arc<dyn AcpBackend>)
                    }
                }
            },
        )
        .await
        .expect("should recover from one transient -32099 exit");

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(res.saved_paths, vec![img.display().to_string()]);
    }

    #[tokio::test]
    async fn aggregates_errors_when_all_accounts_fail() {
        let dir = std::env::temp_dir().join(format!("agyrs-nb-all-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let cfg = two_account_config();
        let health = Mutex::new(AccountHealthTracker::default());

        let err = run_nano_banana_with_connector(
            &cfg,
            &simple_image_req(&dir),
            None,
            Some(&health),
            |_cfg, acct, _perm| async move {
                if acct.id == "default" {
                    Err(anyhow::anyhow!("429 RESOURCE_EXHAUSTED on default"))
                } else {
                    Ok(FakeImageBackend::new(Err(
                        "429 RESOURCE_EXHAUSTED on backup".to_string(),
                    )) as Arc<dyn AcpBackend>)
                }
            },
        )
        .await
        .expect_err("all accounts failing should return aggregated error");

        let _ = std::fs::remove_dir_all(&dir);
        let msg = format!("{err:#}");
        assert!(msg.contains("All 2 Antigravity accounts failed image generation"), "got: {msg}");
        assert!(msg.contains("default:"), "got: {msg}");
        assert!(msg.contains("backup:"), "got: {msg}");
    }

    #[tokio::test]
    async fn failover_triggers_on_inline_quota_message_chunk_without_rpc_error() {
        let dir = std::env::temp_dir().join(format!("agyrs-nb-iq-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("ok.png");
        std::fs::write(&img, b"\x89PNG\r\n\x1a\nfake").unwrap();

        let cfg = two_account_config();
        let health = Mutex::new(AccountHealthTracker::default());
        let attempted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let attempted_clone = Arc::clone(&attempted);
        let img_str = img.display().to_string();

        let res = run_nano_banana_with_connector(
            &cfg,
            &simple_image_req(&dir),
            None,
            Some(&health),
            move |_cfg, acct, _perm| {
                let attempted = Arc::clone(&attempted_clone);
                let img_str = img_str.clone();
                async move {
                    attempted.lock().unwrap().push(acct.id.clone());
                    if acct.id == "default" {
                        // Simulate `agy acp` sending `CortexStepErrorMessage` as `agent_message_chunk` + `end_turn`.
                        Ok(FakeImageBackend::new(Ok(
                            "\n⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h29m44s.\n"
                                .to_string(),
                        )) as Arc<dyn AcpBackend>)
                    } else {
                        Ok(FakeImageBackend::new(Ok(img_str)) as Arc<dyn AcpBackend>)
                    }
                }
            },
        )
        .await
        .expect("image generation should fail over on inline quota banner");

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            *attempted.lock().unwrap(),
            vec!["default".to_string(), "backup".to_string()]
        );
        assert_eq!(res.saved_paths, vec![img.display().to_string()]);
        assert!(
            health
                .lock()
                .await
                .cooldown_remaining_secs("default", Instant::now())
                > 0
        );
    }

    #[test]
    fn strip_file_uri_prefix_and_collect_json_strings_handle_windows_paths() {
        assert_eq!(
            strip_file_uri_prefix("file:///C:/Users/alice/out.png"),
            "C:/Users/alice/out.png"
        );
        assert_eq!(
            strip_file_uri_prefix("file:///tmp/out.png"),
            "/tmp/out.png"
        );
        let mut blobs = Vec::new();
        collect_json_strings(
            &json!({"output": {"path": r"C:\Users\alice\my image.png"}}),
            &mut blobs,
        );
        assert_eq!(blobs, vec![r"C:\Users\alice\my image.png".to_string()]);
    }

    #[tokio::test]
    async fn edit_flow_excludes_reference_images_from_saved_paths_and_output_copy() {
        let dir = std::env::temp_dir().join(format!("agyrs-nb-ref-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ref_img = dir.join("input_ref.png");
        let gen_img = dir.join("generated.png");
        let out_img = dir.join("final_out.png");
        std::fs::write(&ref_img, b"\x89PNG\r\n\x1a\nINPUT-REF").unwrap();
        std::fs::write(&gen_img, b"\x89PNG\r\n\x1a\nGENERATED-NEW").unwrap();

        let cfg = PluginConfig::default();
        let req = ImageGenRequest {
            prompt: "recolor".to_string(),
            output_path: Some(out_img.display().to_string()),
            reference_images: vec![ref_img.display().to_string()],
            aspect_ratio: None,
            style: None,
            cwd: Some(dir.display().to_string()),
        };

        // Model mentions input reference image BEFORE the newly generated image.
        let reply = format!("Edited `{}` -> `{}`", ref_img.display(), gen_img.display());
        let res = run_nano_banana_with_connector(&cfg, &req, None, None, move |_c, _a, _p| {
            let reply = reply.clone();
            async move { Ok(FakeImageBackend::new(Ok(reply)) as Arc<dyn AcpBackend>) }
        })
        .await
        .expect("edit flow should succeed");

        assert_eq!(res.saved_paths, vec![out_img.display().to_string()]);
        assert_eq!(
            std::fs::read(&out_img).unwrap(),
            b"\x89PNG\r\n\x1a\nGENERATED-NEW",
            "output_path must copy the newly generated image, not the input reference image"
        );

        // If generation fails with an inline quota banner while mentioning the reference image,
        // failover must still trigger (not treat the reference image as generated output).
        let cfg2 = two_account_config();
        let health = Mutex::new(AccountHealthTracker::default());
        let ref_str = ref_img.display().to_string();
        let gen_str = gen_img.display().to_string();
        let req2 = ImageGenRequest {
            prompt: "recolor".to_string(),
            output_path: None,
            reference_images: vec![ref_str.clone()],
            aspect_ratio: None,
            style: None,
            cwd: Some(dir.display().to_string()),
        };
        let res2 = run_nano_banana_with_connector(
            &cfg2,
            &req2,
            None,
            Some(&health),
            move |_c, acct, _p| {
                let ref_str = ref_str.clone();
                let gen_str = gen_str.clone();
                async move {
                    if acct.id == "default" {
                        Ok(FakeImageBackend::new(Ok(format!(
                            "⚠ Individual quota reached while editing {ref_str}. Resets in 2h."
                        ))) as Arc<dyn AcpBackend>)
                    } else {
                        Ok(FakeImageBackend::new(Ok(gen_str)) as Arc<dyn AcpBackend>)
                    }
                }
            },
        )
        .await
        .expect("inline quota banner mentioning reference image must fail over");
        assert_eq!(res2.saved_paths, vec![gen_img.display().to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
