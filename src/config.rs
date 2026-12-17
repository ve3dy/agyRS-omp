use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const PROVIDER_ID: &str = "antigravity-acp";
pub const CUSTOM_API_ID: &str = "antigravity-acp-v1";
pub const DEFAULT_APP_DATA_DIR: &str = "antigravity-cli";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ToolMode {
    /// Bridge all OMP tools into `agy acp` via authenticated loopback MCP (default).
    #[default]
    Bridged,
    /// Allow `agy acp` to execute its own built-in tools directly.
    NativeAcp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Ask OMP UI before approving native ACP tools (bridged `omp_*` tools are always approved by OMP itself).
    #[default]
    Default,
    /// Auto-approve read & file-edit tools in native-acp mode; ask before shell/destructive tools.
    AutoEdit,
    /// Auto-approve all ACP tool permission requests in native-acp mode.
    Yolo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginConfig {
    pub agy_bin: Option<String>,
    pub app_data_dir: Option<String>,
    pub tool_mode: ToolMode,
    pub permission_mode: PermissionMode,
    pub batch_coalesce_ms: u64,
    pub tool_call_timeout_secs: u64,
    pub image_model: String,
    pub image_effort: String,
    pub sandbox: bool,
    pub disable_telemetry: bool,
    pub extra_args: Vec<String>,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            agy_bin: None,
            app_data_dir: Some(DEFAULT_APP_DATA_DIR.to_string()),
            tool_mode: ToolMode::Bridged,
            permission_mode: PermissionMode::Default,
            batch_coalesce_ms: 60,
            tool_call_timeout_secs: 600,
            image_model: "gemini-4-hydrogen".to_string(),
            image_effort: "low".to_string(),
            sandbox: false,
            disable_telemetry: true,
            extra_args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredModel {
    pub id: String,
    pub name: String,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    pub context_window: u64,
    pub max_tokens: u64,
    pub reasoning: bool,
    pub supports_images: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsCache {
    pub schema_version: u32,
    pub discovered_at_ms: u64,
    pub agy_version: Option<String>,
    pub tier_name: Option<String>,
    pub models: Vec<DiscoveredModel>,
}

pub fn state_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("AGYRS_OMP_STATE_DIR") {
        if !override_dir.trim().is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".omp").join("agent").join("agyrs-omp")
}

pub fn config_path() -> PathBuf {
    state_dir().join("config.json")
}

pub fn models_cache_path() -> PathBuf {
    state_dir().join("models-cache.json")
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl PluginConfig {
    pub fn load() -> Self {
        let path = config_path();
        let mut cfg = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<PluginConfig>(&raw).unwrap_or_default(),
            Err(_) => PluginConfig::default(),
        };
        if let Ok(bin) = std::env::var("AGYRS_OMP_AGY_BIN") {
            if !bin.trim().is_empty() {
                cfg.agy_bin = Some(bin);
            }
        }
        if let Ok(mode) = std::env::var("AGYRS_OMP_TOOL_MODE") {
            match mode.trim().to_ascii_lowercase().as_str() {
                "bridged" => cfg.tool_mode = ToolMode::Bridged,
                "native-acp" | "native" => cfg.tool_mode = ToolMode::NativeAcp,
                _ => {}
            }
        }
        if let Ok(pmode) = std::env::var("AGYRS_OMP_PERMISSION_MODE") {
            match pmode.trim().to_ascii_lowercase().as_str() {
                "default" => cfg.permission_mode = PermissionMode::Default,
                "auto-edit" | "accept-edits" => cfg.permission_mode = PermissionMode::AutoEdit,
                "yolo" => cfg.permission_mode = PermissionMode::Yolo,
                _ => {}
            }
        }
        cfg
    }

    pub fn save(&self) -> Result<()> {
        let dir = state_dir();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create state dir {}", dir.display()))?;
        let path = config_path();
        let body = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, body)
            .with_context(|| format!("failed to write config {}", path.display()))?;
        Ok(())
    }

    pub fn resolve_agy_bin(&self) -> Result<PathBuf> {
        if let Some(ref explicit) = self.agy_bin {
            let p = PathBuf::from(explicit);
            if p.is_file() {
                return Ok(p);
            }
        }
        if let Ok(path_var) = std::env::var("PATH") {
            for entry in std::env::split_paths(&path_var) {
                let candidate = entry.join("agy");
                if is_executable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
        if let Some(home) = dirs::home_dir() {
            for rel in [
                ".local/bin/agy",
                ".antigravity/bin/agy",
                "bin/agy",
            ] {
                let candidate = home.join(rel);
                if is_executable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
        anyhow::bail!(
            "Could not find `agy` binary in PATH or ~/.local/bin/agy. Set AGYRS_OMP_AGY_BIN or install Antigravity CLI."
        )
    }
}

fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            return meta.permissions().mode() & 0o111 != 0;
        }
    }
    true
}

impl ModelsCache {
    pub fn load() -> Option<Self> {
        let raw = std::fs::read_to_string(models_cache_path()).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn save(&self) -> Result<()> {
        let dir = state_dir();
        std::fs::create_dir_all(&dir)?;
        std::fs::write(models_cache_path(), serde_json::to_string_pretty(self)?)?;
        Ok(())
    }
}

pub fn default_fallback_models() -> Vec<DiscoveredModel> {
    vec![
        DiscoveredModel {
            id: "gemini-4-neon".into(),
            name: "Gemini 4 Neon".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            default_effort: Some("high".into()),
            context_window: 1_048_576,
            max_tokens: 65_536,
            reasoning: true,
            supports_images: true,
        },
        DiscoveredModel {
            id: "gemini-4-carbon".into(),
            name: "Gemini 4 Carbon".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into()],
            default_effort: Some("high".into()),
            context_window: 1_048_576,
            max_tokens: 65_536,
            reasoning: true,
            supports_images: true,
        },
        DiscoveredModel {
            id: "gemini-4-hydrogen".into(),
            name: "Gemini 4 Hydrogen".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            default_effort: Some("high".into()),
            context_window: 1_048_576,
            max_tokens: 65_536,
            reasoning: true,
            supports_images: true,
        },
    ]
}

pub fn infer_context_and_max_tokens(model_id: &str) -> (u64, u64) {
    let lower = model_id.to_ascii_lowercase();
    if lower.starts_with("claude-") {
        (1_000_000, 128_000)
    } else if lower.starts_with("gemini-") {
        (1_048_576, 65_536)
    } else {
        (200_000, 65_536)
    }
}

/// Convert a `DiscoveredModel` into the JSON object shape expected by OMP's `pi.registerProvider`.
pub fn to_omp_model_json(m: &DiscoveredModel) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "id": m.id,
        "name": format!("{} (Antigravity ACP)", m.name),
        "api": CUSTOM_API_ID,
        "reasoning": m.reasoning,
        "input": if m.supports_images { serde_json::json!(["text", "image"]) } else { serde_json::json!(["text"]) },
        "cost": {
            "input": 0,
            "output": 0,
            "cacheRead": 0,
            "cacheWrite": 0
        },
        "contextWindow": m.context_window,
        "maxTokens": m.max_tokens
    });
    if !m.efforts.is_empty() {
        obj["thinking"] = serde_json::json!({
            "mode": "effort",
            "efforts": m.efforts
        });
    }
    obj
}
