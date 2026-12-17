use crate::acp::protocol::SessionNewResult;
use crate::accounts::{
    AccountProfile, DEFAULT_ACCOUNT_ID, DEFAULT_FAILOVER_COOLDOWN_SECS, account_home_dir,
    account_root_dir, validate_account_id,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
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

impl FromStr for ToolMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bridged" => Ok(Self::Bridged),
            "native-acp" | "native" => Ok(Self::NativeAcp),
            other => anyhow::bail!("Invalid toolMode '{other}'; expected 'bridged' or 'native-acp'"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Ask OMP UI before approving native ACP tools (bridged OMP tools are approved by OMP itself).
    Default,
    /// Auto-approve read & file-edit tools in native-acp mode; ask before shell/destructive tools.
    AutoEdit,
    /// Auto-approve all ACP tool permission requests (default; passes `--dangerously-skip-permissions` to `agy acp`).
    #[default]
    Yolo,
}

impl FromStr for PermissionMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "default" => Ok(Self::Default),
            "auto-edit" | "accept-edits" => Ok(Self::AutoEdit),
            "yolo" => Ok(Self::Yolo),
            other => anyhow::bail!(
                "Invalid permissionMode '{other}'; expected 'default', 'auto-edit', or 'yolo'"
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardProfile {
    /// Bridged OMP mode: hard-block all native Antigravity tools via PreToolUse hook.
    Bridged,
    /// Native ACP mode: clean isolated gemini-dir without blocking native tools.
    NativeAcp,
    /// Nano Banana runner: allow only `image-generator` subagent + force_ask on `read_file`.
    ImageRunner,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginConfig {
    pub agy_bin: Option<String>,
    pub app_data_dir: Option<String>,
    pub active_account: String,
    pub accounts: Vec<AccountProfile>,
    pub auto_failover: bool,
    pub failover_cooldown_secs: u64,
    pub tool_mode: ToolMode,
    pub permission_mode: PermissionMode,
    pub batch_coalesce_ms: u64,
    pub tool_call_timeout_secs: u64,
    pub image_model: String,
    pub image_effort: String,
    pub sandbox: bool,
    pub disable_telemetry: bool,
    pub dangerously_skip_permissions: bool,
    pub isolate_gemini_dir: bool,
    pub include_default_customizations: bool,
    pub auto_update_check: bool,
    pub extra_args: Vec<String>,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            agy_bin: None,
            app_data_dir: Some(DEFAULT_APP_DATA_DIR.to_string()),
            active_account: DEFAULT_ACCOUNT_ID.to_string(),
            accounts: vec![AccountProfile::default_system()],
            auto_failover: true,
            failover_cooldown_secs: DEFAULT_FAILOVER_COOLDOWN_SECS,
            tool_mode: ToolMode::Bridged,
            permission_mode: PermissionMode::Yolo,
            batch_coalesce_ms: 20,
            tool_call_timeout_secs: 600,
            image_model: "gemini-4-hydrogen".to_string(),
            image_effort: "low".to_string(),
            sandbox: false,
            disable_telemetry: true,
            dangerously_skip_permissions: true,
            isolate_gemini_dir: true,
            include_default_customizations: false,
            auto_update_check: true,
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
    if let Ok(override_dir) = std::env::var("AGYRS_OMP_STATE_DIR")
        && !override_dir.trim().is_empty() {
            return PathBuf::from(override_dir);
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

pub fn update_check_path() -> PathBuf {
    state_dir().join("update-check.json")
}

/// Atomically write a file by writing to a sibling temp file and renaming into place,
/// preventing corruption when multiple OMP sessions run concurrently.
pub fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create dir {}", parent.display()))?;
    }
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state"),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = path.with_file_name(tmp_name);
    std::fs::write(&tmp_path, bytes)
        .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("failed to rename into {}", path.display()));
    }
    Ok(())
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Prepare an isolated `--gemini-dir` under `state_dir()` (or under `accounts/<id>/` for isolated
/// accounts) so `agy acp` does not load unrelated user Antigravity MCP servers/skills/rules and
/// installs our compiled Rust `PreToolUse` guard hook for 100% tool-exclusivity enforcement.
///
/// For isolated accounts (`isolated_home == true`), also links `<gemini_dir>/<app_data_dir>` to
/// `../home/.gemini/<app_data_dir>` so `agy acp` shares the exact file-based OAuth token written
/// by `agy login` (and read by `agy login --status` / `agy usage` / `agy logout`).
pub fn ensure_isolated_gemini_dir_for_account(
    profile: GuardProfile,
    account: &AccountProfile,
    app_data_dir: Option<&str>,
) -> Result<PathBuf> {
    let subdir = match profile {
        GuardProfile::Bridged => "agy-gemini-bridged",
        GuardProfile::NativeAcp => "agy-gemini-native",
        GuardProfile::ImageRunner => "agy-gemini-image",
    };
    let root = if account.isolated_home {
        account_root_dir(&account.id).join(subdir)
    } else {
        state_dir().join(subdir)
    };
    let config_dir = root.join("config");
    std::fs::create_dir_all(&config_dir)
        .with_context(|| format!("failed to create isolated gemini dir {}", config_dir.display()))?;

    if account.isolated_home {
        let app_dir_name = app_data_dir
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_APP_DATA_DIR);
        link_isolated_app_data_dir(&root, &account.id, app_dir_name)?;
    }

    let hooks_path = config_dir.join("hooks.json");
    match profile {
        GuardProfile::NativeAcp => {
            if hooks_path.exists() {
                let _ = std::fs::remove_file(&hooks_path);
            }
        }
        GuardProfile::Bridged | GuardProfile::ImageRunner => {
            let exe = std::env::current_exe().context("failed to resolve agyrs-omp executable path")?;
            let mode_arg = match profile {
                GuardProfile::Bridged => "bridged",
                GuardProfile::ImageRunner => "image",
                GuardProfile::NativeAcp => unreachable!(),
            };
            let quoted_exe = quote_hook_command_path(&exe.display().to_string());
            let cmd = format!("{quoted_exe} hook-guard --mode {mode_arg}");
            let hooks_doc = json!({
                "agyrs-omp-tool-guard": {
                    "PreToolUse": [
                        {
                            "matcher": "*",
                            "hooks": [
                                {
                                    "type": "command",
                                    "command": cmd,
                                    "timeout": 5
                                }
                            ]
                        }
                    ]
                }
            });
            let body = serde_json::to_string_pretty(&hooks_doc)?;
            let needs_write = std::fs::read_to_string(&hooks_path)
                .map(|existing| existing != body)
                .unwrap_or(true);
            if needs_write {
                write_file_atomic(&hooks_path, body.as_bytes()).with_context(|| {
                    format!("failed to write PreToolUse hooks at {}", hooks_path.display())
                })?;
            }
        }
    }

    Ok(root)
}

fn link_isolated_app_data_dir(
    gemini_dir: &Path,
    account_id: &str,
    app_dir_name: &str,
) -> Result<()> {
    let home_app_data = account_home_dir(account_id)
        .join(".gemini")
        .join(app_dir_name);
    std::fs::create_dir_all(&home_app_data).with_context(|| {
        format!(
            "failed to create isolated home app data dir {}",
            home_app_data.display()
        )
    })?;
    let profile_app_data = gemini_dir.join(app_dir_name);

    #[cfg(unix)]
    {
        let rel_target = PathBuf::from("..")
            .join("home")
            .join(".gemini")
            .join(app_dir_name);
        if let Ok(meta) = std::fs::symlink_metadata(&profile_app_data) {
            if meta.file_type().is_symlink() {
                if std::fs::read_link(&profile_app_data).ok().as_deref() == Some(rel_target.as_path())
                {
                    return Ok(());
                }
                let _ = std::fs::remove_file(&profile_app_data);
            } else if meta.is_dir() {
                // Preserve any existing token files if an older version created a real dir here.
                for rel_file in [
                    "antigravity-oauth-token-unified",
                    "antigravity-oauth-token-unified-session",
                ] {
                    let src = profile_app_data.join(rel_file);
                    let dst = home_app_data.join(rel_file);
                    if src.is_file() && !dst.exists() {
                        let _ = std::fs::copy(&src, &dst);
                    }
                }
                let _ = std::fs::remove_dir_all(&profile_app_data);
            } else {
                let _ = std::fs::remove_file(&profile_app_data);
            }
        }
        std::os::unix::fs::symlink(&rel_target, &profile_app_data).with_context(|| {
            format!(
                "failed to symlink {} -> {}",
                profile_app_data.display(),
                rel_target.display()
            )
        })?;
    }

    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(&profile_app_data)?;
        for rel_file in [
            "antigravity-oauth-token-unified",
            "antigravity-oauth-token-unified-session",
            "cache/onboarding.json",
        ] {
            let src = home_app_data.join(rel_file);
            let dst = profile_app_data.join(rel_file);
            if src.is_file() {
                if let Some(parent) = dst.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::copy(&src, &dst);
            }
        }
    }

    Ok(())
}

fn quote_hook_command_path(s: &str) -> String {
    #[cfg(windows)]
    {
        format!("\"{}\"", s.replace('"', "\"\""))
    }
    #[cfg(not(windows))]
    {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

impl PluginConfig {
    pub fn load() -> Self {
        let path = config_path();
        let mut cfg = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<PluginConfig>(&raw).unwrap_or_default(),
            Err(_) => PluginConfig::default(),
        };
        if let Ok(bin) = std::env::var("AGYRS_OMP_AGY_BIN")
            && !bin.trim().is_empty() {
                cfg.agy_bin = Some(bin);
            }
        if let Ok(mode) = std::env::var("AGYRS_OMP_TOOL_MODE")
            && let Ok(parsed) = ToolMode::from_str(&mode) {
                cfg.tool_mode = parsed;
            }
        if let Ok(pmode) = std::env::var("AGYRS_OMP_PERMISSION_MODE")
            && let Ok(parsed) = PermissionMode::from_str(&pmode) {
                cfg.permission_mode = parsed;
            }
        if let Ok(val) = std::env::var("AGYRS_OMP_ISOLATE_GEMINI_DIR")
            && let Some(b) = parse_env_bool(&val) {
                cfg.isolate_gemini_dir = b;
            }
        if let Ok(val) = std::env::var("AGYRS_OMP_DANGEROUSLY_SKIP_PERMISSIONS")
            && let Some(b) = parse_env_bool(&val)
        {
            cfg.dangerously_skip_permissions = b;
        }
        if let Ok(val) = std::env::var("AGYRS_OMP_NO_UPDATE_CHECK")
            && parse_env_bool(&val) == Some(true)
        {
            cfg.auto_update_check = false;
        }
        if let Ok(val) = std::env::var("AGYRS_OMP_AUTO_FAILOVER")
            && let Some(b) = parse_env_bool(&val)
        {
            cfg.auto_failover = b;
        }
        cfg.normalize_accounts();
        if let Ok(acct) = std::env::var("AGYRS_OMP_ACCOUNT")
            && let Ok(norm) = validate_account_id(&acct)
            && cfg.find_account(&norm).is_some_and(|a| !a.disabled)
        {
            cfg.active_account = norm;
        }
        cfg
    }

    pub fn normalize_accounts(&mut self) {
        let mut seen = std::collections::HashSet::new();
        let mut cleaned = Vec::with_capacity(self.accounts.len().max(1));
        for mut acct in std::mem::take(&mut self.accounts) {
            if let Ok(norm) = validate_account_id(&acct.id)
                && seen.insert(norm.clone())
            {
                acct.id = norm;
                cleaned.push(acct);
            }
        }
        if cleaned.is_empty() {
            cleaned.push(AccountProfile::default_system());
        }
        self.accounts = cleaned;
        self.failover_cooldown_secs = self.failover_cooldown_secs.clamp(15, 3600);

        let active_norm = validate_account_id(&self.active_account).ok();
        let active_valid = active_norm
            .as_deref()
            .and_then(|id| self.accounts.iter().find(|a| a.id == id && !a.disabled))
            .is_some();
        if let Some(id) = active_norm.filter(|_| active_valid) {
            self.active_account = id;
        } else {
            self.active_account = self
                .accounts
                .iter()
                .find(|a| !a.disabled)
                .unwrap_or(&self.accounts[0])
                .id
                .clone();
        }
    }

    pub fn active_account_profile(&self) -> AccountProfile {
        self.accounts
            .iter()
            .find(|a| a.id == self.active_account)
            .cloned()
            .or_else(|| self.accounts.first().cloned())
            .unwrap_or_else(AccountProfile::default_system)
    }

    pub fn find_account(&self, raw_id: &str) -> Option<&AccountProfile> {
        let norm = validate_account_id(raw_id).ok()?;
        self.accounts.iter().find(|a| a.id == norm)
    }

    pub fn find_account_mut(&mut self, raw_id: &str) -> Option<&mut AccountProfile> {
        let norm = validate_account_id(raw_id).ok()?;
        self.accounts.iter_mut().find(|a| a.id == norm)
    }

    pub fn add_account(&mut self, raw_id: &str) -> Result<AccountProfile> {
        self.normalize_accounts();
        let profile = AccountProfile::new_isolated(raw_id)?;
        if self.accounts.iter().any(|a| a.id == profile.id) {
            anyhow::bail!("Account '{}' already exists", profile.id);
        }
        self.accounts.push(profile.clone());
        Ok(profile)
    }

    pub fn set_active_account(&mut self, raw_id: &str) -> Result<AccountProfile> {
        self.normalize_accounts();
        let norm = validate_account_id(raw_id)?;
        let Some(acct) = self.accounts.iter().find(|a| a.id == norm).cloned() else {
            let names: Vec<&str> = self.accounts.iter().map(|a| a.id.as_str()).collect();
            anyhow::bail!(
                "Unknown account '{norm}'. Available accounts: {}",
                names.join(", ")
            );
        };
        if acct.disabled {
            anyhow::bail!(
                "Account '{norm}' is disabled. Enable it first with `/agyrs account enable {norm}`"
            );
        }
        self.active_account = norm;
        Ok(acct)
    }

    pub fn remove_account(&mut self, raw_id: &str) -> Result<AccountProfile> {
        self.normalize_accounts();
        let norm = validate_account_id(raw_id)?;
        if norm == DEFAULT_ACCOUNT_ID {
            anyhow::bail!(
                "Cannot remove the built-in '{DEFAULT_ACCOUNT_ID}' account. You can disable it instead."
            );
        }
        let Some(pos) = self.accounts.iter().position(|a| a.id == norm) else {
            anyhow::bail!("Unknown account '{norm}'");
        };
        if self.accounts.len() <= 1 {
            anyhow::bail!("Cannot remove the last remaining account");
        }
        let removed = self.accounts.remove(pos);
        if self.active_account == removed.id {
            self.active_account = self
                .accounts
                .iter()
                .find(|a| !a.disabled)
                .unwrap_or(&self.accounts[0])
                .id
                .clone();
        }
        Ok(removed)
    }

    pub fn set_account_disabled(&mut self, raw_id: &str, disabled: bool) -> Result<AccountProfile> {
        self.normalize_accounts();
        let norm = validate_account_id(raw_id)?;
        let Some(idx) = self.accounts.iter().position(|a| a.id == norm) else {
            anyhow::bail!("Unknown account '{norm}'");
        };
        if disabled {
            let other_enabled = self
                .accounts
                .iter()
                .enumerate()
                .any(|(i, a)| i != idx && !a.disabled);
            if !other_enabled {
                anyhow::bail!("Cannot disable '{norm}': at least one account must remain enabled");
            }
        }
        self.accounts[idx].disabled = disabled;
        if disabled
            && self.active_account == norm
            && let Some(next) = self.accounts.iter().find(|a| !a.disabled)
        {
            self.active_account = next.id.clone();
        }
        Ok(self.accounts[idx].clone())
    }

    pub fn update_account_metadata(
        &mut self,
        account_id: &str,
        email: Option<String>,
        tier_name: Option<String>,
    ) -> bool {
        let Some(acct) = self.find_account_mut(account_id) else {
            return false;
        };
        let mut changed = false;
        if email.is_some() && acct.email != email {
            acct.email = email;
            changed = true;
        }
        if tier_name.is_some() && acct.tier_name != tier_name {
            acct.tier_name = tier_name;
            changed = true;
        }
        changed
    }

    pub fn clear_account_metadata(&mut self, account_id: &str) -> bool {
        let Some(acct) = self.find_account_mut(account_id) else {
            return false;
        };
        let changed = acct.email.is_some() || acct.tier_name.is_some();
        acct.email = None;
        acct.tier_name = None;
        changed
    }

    pub fn enabled_account_count(&self) -> usize {
        self.accounts.iter().filter(|a| !a.disabled).count()
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path();
        let body = serde_json::to_string_pretty(self)?;
        write_file_atomic(&path, body.as_bytes())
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
        #[cfg(windows)]
        let bin_names: &[&str] = &["agy.exe", "agy.cmd", "agy"];
        #[cfg(not(windows))]
        let bin_names: &[&str] = &["agy"];

        if let Ok(path_var) = std::env::var("PATH") {
            for entry in std::env::split_paths(&path_var) {
                for name in bin_names {
                    let candidate = entry.join(name);
                    if is_executable(&candidate) {
                        return Ok(candidate);
                    }
                }
            }
        }
        if let Some(home) = dirs::home_dir() {
            for rel_dir in [".local/bin", ".antigravity/bin", "bin"] {
                for name in bin_names {
                    let candidate = home.join(rel_dir).join(name);
                    if is_executable(&candidate) {
                        return Ok(candidate);
                    }
                }
            }
        }
        anyhow::bail!(
            "Could not find `agy` binary in PATH or ~/.local/bin/agy. Set AGYRS_OMP_AGY_BIN or install Antigravity CLI."
        )
    }

    pub fn should_skip_agy_permissions(&self, profile: GuardProfile) -> bool {
        if !self.dangerously_skip_permissions {
            return false;
        }
        match profile {
            // In bridged mode, OMP handles all tool approvals while PreToolUse hook-guard blocks
            // native Antigravity tools, so skipping ACP permission prompts avoids extra RPC hops.
            GuardProfile::Bridged | GuardProfile::ImageRunner => true,
            // In native-acp mode, honor explicit non-yolo permission_mode if the user asked for prompts.
            GuardProfile::NativeAcp => self.permission_mode == PermissionMode::Yolo,
        }
    }

    pub fn guard_profile(&self) -> GuardProfile {
        match self.tool_mode {
            ToolMode::Bridged => GuardProfile::Bridged,
            ToolMode::NativeAcp => GuardProfile::NativeAcp,
        }
    }
}

fn parse_env_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        if !path.is_file() {
            return false;
        }
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|meta| meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

impl ModelsCache {
    pub fn load() -> Option<Self> {
        let raw = std::fs::read_to_string(models_cache_path()).ok()?;
        let parsed: Self = serde_json::from_str(&raw).ok()?;
        if parsed.schema_version != 1 {
            return None;
        }
        Some(parsed)
    }

    pub fn save(&self) -> Result<()> {
        let body = serde_json::to_string_pretty(self)?;
        write_file_atomic(&models_cache_path(), body.as_bytes())?;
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

/// Build a `ModelsCache` from a live `session/new` probe response.
pub fn build_models_cache(session: &SessionNewResult, agy_version: Option<String>) -> ModelsCache {
    let effort_order = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

    let mut efforts_by_base: HashMap<String, Vec<String>> = HashMap::new();
    let mut current_default_by_base: HashMap<String, String> = HashMap::new();

    if let Some(ref models_info) = session.models {
        if let Some(ref current_id) = models_info.current_model_id {
            for eff in effort_order {
                let suffix = format!("-{eff}");
                if let Some(base) = current_id.strip_suffix(&suffix) {
                    current_default_by_base.insert(base.to_string(), eff.to_string());
                    break;
                }
            }
        }
        for m in &models_info.available_models {
            for eff in effort_order {
                let suffix = format!("-{eff}");
                if let Some(base) = m.model_id.strip_suffix(&suffix) {
                    let entry = efforts_by_base.entry(base.to_string()).or_default();
                    if !entry.iter().any(|e| e == eff) {
                        entry.push(eff.to_string());
                    }
                    break;
                }
            }
        }
    }

    // If `thought_level` configOption reports a current value for the active model, capture it too.
    let active_model_base = session
        .config_options
        .iter()
        .find(|c| c.id == "model")
        .and_then(|c| c.current_value.clone());
    let active_thought = session
        .config_options
        .iter()
        .find(|c| c.id == "thought_level")
        .and_then(|c| c.current_value.clone());
    if let (Some(base), Some(thought)) = (active_model_base, active_thought) {
        current_default_by_base.entry(base).or_insert(thought);
    }

    for list in efforts_by_base.values_mut() {
        list.sort_by_key(|e| {
            effort_order
                .iter()
                .position(|k| k == e)
                .unwrap_or(usize::MAX)
        });
    }

    let mut discovered = Vec::new();

    if let Some(model_cfg) = session.config_options.iter().find(|c| c.id == "model") {
        for opt in &model_cfg.options {
            let (ctx_win, max_tok) = infer_context_and_max_tokens(&opt.value);
            let efforts = efforts_by_base.remove(&opt.value).unwrap_or_default();
            let default_effort = current_default_by_base
                .remove(&opt.value)
                .filter(|eff| efforts.iter().any(|e| e == eff))
                .or_else(|| {
                    if efforts.iter().any(|e| e == "high") {
                        Some("high".to_string())
                    } else if efforts.iter().any(|e| e == "medium") {
                        Some("medium".to_string())
                    } else {
                        efforts.last().cloned()
                    }
                });
            discovered.push(DiscoveredModel {
                id: opt.value.clone(),
                name: opt.name.clone(),
                efforts,
                default_effort,
                context_window: ctx_win,
                max_tokens: max_tok,
                reasoning: true,
                supports_images: true,
            });
        }
    } else if let Some(ref models_info) = session.models {
        for m in &models_info.available_models {
            let (ctx_win, max_tok) = infer_context_and_max_tokens(&m.model_id);
            discovered.push(DiscoveredModel {
                id: m.model_id.clone(),
                name: m.name.clone(),
                efforts: vec![],
                default_effort: None,
                context_window: ctx_win,
                max_tokens: max_tok,
                reasoning: true,
                supports_images: true,
            });
        }
    }

    let tier_name = session
        .meta
        .as_ref()
        .and_then(|m| m.pointer("/antigravity/tier/name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    ModelsCache {
        schema_version: 1,
        discovered_at_ms: now_ms(),
        agy_version,
        tier_name,
        models: discovered,
    }
}

/// Resolve an OMP thinking level (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`,
/// `auto`, `persistent`, or `None`) onto a valid Antigravity `thought_level` for `model_id`.
pub fn resolve_effort(
    models: &[DiscoveredModel],
    model_id: &str,
    requested: Option<&str>,
    disable_reasoning: bool,
) -> Option<String> {
    let model = models.iter().find(|m| m.id == model_id);
    let supported = model.map(|m| m.efforts.as_slice()).unwrap_or(&[]);
    if supported.is_empty() {
        return None;
    }
    if disable_reasoning {
        return Some(supported[0].clone());
    }
    let req = match requested {
        Some(r) if !r.trim().is_empty() => r.trim().to_ascii_lowercase(),
        _ => {
            return model
                .and_then(|m| m.default_effort.clone())
                .or_else(|| supported.last().cloned());
        }
    };

    if let Some(exact) = supported.iter().find(|e| *e == &req) {
        return Some(exact.clone());
    }

    match req.as_str() {
        "off" | "none" | "minimal" => Some(supported[0].clone()),
        "auto" | "persistent" => model
            .and_then(|m| m.default_effort.clone())
            .or_else(|| supported.iter().find(|e| *e == "high").cloned())
            .or_else(|| supported.last().cloned()),
        "xhigh" | "max" => supported
            .iter()
            .find(|e| *e == "xhigh")
            .or_else(|| supported.iter().find(|e| *e == "high"))
            .or_else(|| supported.last())
            .cloned(),
        _ => supported
            .iter()
            .find(|e| *e == "high")
            .or_else(|| supported.last())
            .cloned(),
    }
}

/// Convert a `DiscoveredModel` into the JSON object shape expected by OMP's `pi.registerProvider`.
pub fn to_omp_model_json(m: &DiscoveredModel) -> serde_json::Value {
    let mut obj = json!({
        "id": m.id,
        "name": format!("{} (Antigravity ACP)", m.name),
        "api": CUSTOM_API_ID,
        "reasoning": m.reasoning,
        "promptCache": true,
        "input": if m.supports_images { json!(["text", "image"]) } else { json!(["text"]) },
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
        obj["thinking"] = json!({
            "mode": "effort",
            "efforts": m.efforts
        });
    }
    obj
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::protocol::{AvailableModel, ConfigOption, ConfigSelectOption, ModelsInfo};

    #[test]
    fn mode_from_str_accepts_all_aliases() {
        assert_eq!(ToolMode::from_str("bridged").unwrap(), ToolMode::Bridged);
        assert_eq!(ToolMode::from_str("native").unwrap(), ToolMode::NativeAcp);
        assert_eq!(ToolMode::from_str("native-acp").unwrap(), ToolMode::NativeAcp);
        assert!(ToolMode::from_str("invalid").is_err());

        assert_eq!(
            PermissionMode::from_str("accept-edits").unwrap(),
            PermissionMode::AutoEdit
        );
        assert_eq!(
            PermissionMode::from_str("auto-edit").unwrap(),
            PermissionMode::AutoEdit
        );
        assert_eq!(PermissionMode::from_str("yolo").unwrap(), PermissionMode::Yolo);
    }

    #[test]
    fn build_models_cache_uses_current_and_prefers_high_default() {
        let session = SessionNewResult {
            session_id: "s1".into(),
            models: Some(ModelsInfo {
                current_model_id: Some("gemini-4-neon-high".into()),
                available_models: vec![
                    AvailableModel {
                        model_id: "claude-opus-5-5-low".into(),
                        name: "Claude Opus (Low)".into(),
                    },
                    AvailableModel {
                        model_id: "claude-opus-5-5-high".into(),
                        name: "Claude Opus (High)".into(),
                    },
                    AvailableModel {
                        model_id: "gemini-4-neon-low".into(),
                        name: "Neon (Low)".into(),
                    },
                    AvailableModel {
                        model_id: "gemini-4-neon-high".into(),
                        name: "Neon (High)".into(),
                    },
                ],
            }),
            modes: None,
            config_options: vec![ConfigOption {
                id: "model".into(),
                name: "Model".into(),
                category: Some("model".into()),
                kind: Some("select".into()),
                current_value: Some("gemini-4-neon".into()),
                options: vec![
                    ConfigSelectOption {
                        value: "gemini-4-neon".into(),
                        name: "Gemini 4 Neon".into(),
                        description: None,
                    },
                    ConfigSelectOption {
                        value: "claude-opus-5-5".into(),
                        name: "Claude Opus 5.5".into(),
                        description: None,
                    },
                ],
            }],
            meta: None,
        };

        let cache = build_models_cache(&session, Some("1.5.32".into()));
        let neon = cache.models.iter().find(|m| m.id == "gemini-4-neon").unwrap();
        let opus = cache.models.iter().find(|m| m.id == "claude-opus-5-5").unwrap();
        assert_eq!(neon.default_effort.as_deref(), Some("high"));
        assert_eq!(opus.default_effort.as_deref(), Some("high"));
        assert_eq!(neon.efforts, vec!["low", "high"]);
    }

    #[test]
    fn resolve_effort_clamps_omp_levels() {
        let models = default_fallback_models();
        assert_eq!(
            resolve_effort(&models, "gemini-4-neon", Some("off"), false).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_effort(&models, "gemini-4-carbon", Some("max"), false).as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_effort(&models, "gemini-4-neon", Some("max"), false).as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            resolve_effort(&models, "gemini-4-neon", Some("auto"), false).as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_effort(&models, "gemini-4-neon", Some("high"), true).as_deref(),
            Some("low")
        );
    }

    #[test]
    fn config_account_management_lifecycle() {
        let mut cfg = PluginConfig::default();
        assert_eq!(cfg.active_account, "default");
        assert_eq!(cfg.accounts.len(), 1);
        assert!(!cfg.active_account_profile().isolated_home);
        assert!(cfg.auto_failover);

        let work = cfg.add_account("Work").unwrap();
        assert_eq!(work.id, "work");
        assert!(work.isolated_home);
        assert!(cfg.add_account("work").is_err());

        cfg.set_active_account("work").unwrap();
        assert_eq!(cfg.active_account, "work");

        // Disabling active account auto-switches to remaining enabled account.
        cfg.set_account_disabled("work", true).unwrap();
        assert_eq!(cfg.active_account, "default");
        // Cannot disable last enabled account.
        assert!(cfg.set_account_disabled("default", true).is_err());
        // Cannot switch to disabled account.
        assert!(cfg.set_active_account("work").is_err());

        cfg.set_account_disabled("work", false).unwrap();
        cfg.set_active_account("work").unwrap();

        // Removing active non-default account falls back to default.
        assert!(cfg.remove_account("default").is_err());
        let removed = cfg.remove_account("work").unwrap();
        assert_eq!(removed.id, "work");
        assert_eq!(cfg.active_account, "default");

        // normalize_accounts recovers if active_account points to a disabled account.
        cfg.add_account("backup").unwrap();
        cfg.accounts
            .iter_mut()
            .find(|a| a.id == "backup")
            .unwrap()
            .disabled = true;
        cfg.active_account = "backup".to_string();
        cfg.normalize_accounts();
        assert_eq!(cfg.active_account, "default");
    }
}
