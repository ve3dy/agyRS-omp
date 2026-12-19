use crate::accounts::{
    AccountProfile, DEFAULT_ACCOUNT_ID, DEFAULT_FAILOVER_COOLDOWN_SECS, account_home_dir,
    account_root_dir, validate_account_id,
};
use crate::fs_util::{
    ConfigFileLock, copy_private_file, create_private_dir_all, purge_token_files_in_dir,
    write_private_file_atomic,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

pub const PROVIDER_ID: &str = "antigravity-acp";
pub const CUSTOM_API_ID: &str = "antigravity-acp-v1";
pub const DEFAULT_APP_DATA_DIR: &str = "antigravity-cli";
pub const DEFAULT_IDLE_STALL_TIMEOUT_SECS: u64 = 180;

fn default_idle_stall_timeout_secs() -> u64 {
    DEFAULT_IDLE_STALL_TIMEOUT_SECS
}

/// Clamp idle stall timeout seconds: `0` stays `0` (disabled), non-zero clamps to `15..=3600`.
pub fn clamp_idle_stall_timeout_secs(secs: u64) -> u64 {
    if secs == 0 {
        0
    } else {
        secs.clamp(15, 3600)
    }
}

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
    #[serde(
        rename = "idleStallTimeoutSecs",
        alias = "idle_stall_timeout_secs",
        default = "default_idle_stall_timeout_secs"
    )]
    pub idle_stall_timeout_secs: u64,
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
            idle_stall_timeout_secs: DEFAULT_IDLE_STALL_TIMEOUT_SECS,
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

pub fn state_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("AGYRS_OMP_STATE_DIR")
        && !override_dir.trim().is_empty()
    {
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

pub(crate) const ISOLATED_TOKEN_FILES: &[&str] = &[
    "antigravity-oauth-token-unified",
    "antigravity-oauth-token-unified-session",
    "cache/onboarding.json",
];

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Validate an `--app_data_dir` directory name as a single safe path component (no separators,
/// traversal, control chars, or Windows reserved device names).
pub fn validate_app_data_dir_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("app_data_dir cannot be empty");
    }
    if trimmed.len() > 64 {
        anyhow::bail!("app_data_dir '{trimmed}' is too long (maximum 64 characters)");
    }
    if trimmed.starts_with('.') || trimmed.ends_with('.') || trimmed.contains("..") {
        anyhow::bail!("Invalid app_data_dir '{trimmed}': cannot start/end with '.' or contain '..'");
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        anyhow::bail!(
            "Invalid app_data_dir '{trimmed}': only ASCII letters, digits, '.', '-' and '_' are allowed"
        );
    }
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    if WINDOWS_RESERVED_NAMES.contains(&stem.as_str()) {
        anyhow::bail!("Invalid app_data_dir '{trimmed}': reserved device name");
    }
    Ok(trimmed.to_string())
}

/// Resolve and validate `app_data_dir`, falling back to `DEFAULT_APP_DATA_DIR` when unset/blank.
pub fn resolve_safe_app_data_dir(app_data_dir: Option<&str>) -> Result<String> {
    match app_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => validate_app_data_dir_name(raw),
        None => Ok(DEFAULT_APP_DATA_DIR.to_string()),
    }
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
    create_private_dir_all(&root)?;
    create_private_dir_all(&config_dir)
        .with_context(|| format!("failed to create isolated gemini dir {}", config_dir.display()))?;

    if account.isolated_home {
        let app_dir_name = resolve_safe_app_data_dir(app_data_dir)?;
        link_isolated_app_data_dir(&root, &account.id, &app_dir_name)?;
    }

    let hooks_path = config_dir.join("hooks.json");
    match profile {
        GuardProfile::NativeAcp => {
            if hooks_path.exists() {
                let _ = std::fs::remove_file(&hooks_path);
            }
        }
        GuardProfile::Bridged | GuardProfile::ImageRunner => {
            let exe =
                std::env::current_exe().context("failed to resolve agyrs-omp executable path")?;
            let exe_str = {
                let raw = exe.to_string_lossy();
                if let Some(stripped) = raw.strip_suffix(" (deleted)")
                    && Path::new(stripped).exists()
                {
                    stripped.to_string()
                } else {
                    raw.into_owned()
                }
            };
            let mode_arg = match profile {
                GuardProfile::Bridged => "bridged",
                GuardProfile::ImageRunner => "image",
                GuardProfile::NativeAcp => unreachable!(),
            };
            let quoted_exe = quote_hook_command_path(&exe_str);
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
                write_private_file_atomic(&hooks_path, body.as_bytes()).with_context(|| {
                    format!("failed to write PreToolUse hooks at {}", hooks_path.display())
                })?;
            }
        }
    }

    Ok(root)
}

/// Synchronize OAuth token files from `home_app_data` into `profile_app_data` (used on non-Unix
/// targets where symlinks may require elevated privileges). Crucially mirrors deletions: when a
/// token file is absent from `home_app_data` (e.g. after logout), any stale copy in
/// `profile_app_data` is deleted so logged-out credentials can never survive or resurrect.
#[cfg(any(not(unix), test))]
pub fn sync_isolated_token_files(home_app_data: &Path, profile_app_data: &Path) -> Result<()> {
    create_private_dir_all(profile_app_data)?;
    for rel_file in ISOLATED_TOKEN_FILES {
        let src = home_app_data.join(rel_file);
        let dst = profile_app_data.join(rel_file);
        if src.is_file() {
            copy_private_file(&src, &dst)?;
        } else if dst.exists() || dst.symlink_metadata().is_ok() {
            let _ = crate::fs_util::remove_file_resilient(&dst);
        }
    }
    Ok(())
}

/// Purge all OAuth token/session files for an isolated account across its `home` directory AND all
/// profile `--gemini-dir` directories (`bridged`, `native`, `image`), ensuring logout/removal never
/// leaves stale credential copies behind on any platform (especially Windows).
pub fn purge_isolated_account_tokens(account_id: &str, app_data_dir: Option<&str>) -> Result<()> {
    let norm = validate_account_id(account_id)?;
    let app_dir_name = resolve_safe_app_data_dir(app_data_dir)?;
    let mut dirs_to_clean = vec![
        account_home_dir(&norm).join(".gemini").join(&app_dir_name),
        account_root_dir(&norm)
            .join("agy-gemini-bridged")
            .join(&app_dir_name),
        account_root_dir(&norm)
            .join("agy-gemini-native")
            .join(&app_dir_name),
        account_root_dir(&norm)
            .join("agy-gemini-image")
            .join(&app_dir_name),
    ];
    dirs_to_clean.dedup();

    for dir in dirs_to_clean {
        purge_token_files_in_dir(&dir, false)?;
    }
    Ok(())
}

fn link_isolated_app_data_dir(
    gemini_dir: &Path,
    account_id: &str,
    app_dir_name: &str,
) -> Result<()> {
    let app_dir_name = validate_app_data_dir_name(app_dir_name)?;
    let account_home = account_home_dir(account_id);
    create_private_dir_all(&account_home)?;
    let home_app_data = account_home.join(".gemini").join(&app_dir_name);
    create_private_dir_all(&home_app_data).with_context(|| {
        format!(
            "failed to create isolated home app data dir {}",
            home_app_data.display()
        )
    })?;
    let profile_app_data = gemini_dir.join(&app_dir_name);

    #[cfg(unix)]
    {
        let rel_target = PathBuf::from("..")
            .join("home")
            .join(".gemini")
            .join(&app_dir_name);
        if let Ok(meta) = std::fs::symlink_metadata(&profile_app_data) {
            if meta.file_type().is_symlink() {
                if std::fs::read_link(&profile_app_data).ok().as_deref()
                    == Some(rel_target.as_path())
                {
                    return Ok(());
                }
                let _ = std::fs::remove_file(&profile_app_data);
            } else if meta.is_dir() {
                // Preserve any existing token files if an older version created a real dir here.
                for rel_file in ISOLATED_TOKEN_FILES {
                    let src = profile_app_data.join(rel_file);
                    let dst = home_app_data.join(rel_file);
                    if src.is_file() && !dst.exists() {
                        if let Some(parent) = dst.parent() {
                            let _ = create_private_dir_all(parent);
                        }
                        let _ = copy_private_file(&src, &dst);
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
        sync_isolated_token_files(&home_app_data, &profile_app_data)?;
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
            && !bin.trim().is_empty()
        {
            cfg.agy_bin = Some(bin);
        }
        if let Ok(mode) = std::env::var("AGYRS_OMP_TOOL_MODE")
            && let Ok(parsed) = ToolMode::from_str(&mode)
        {
            cfg.tool_mode = parsed;
        }
        if let Ok(pmode) = std::env::var("AGYRS_OMP_PERMISSION_MODE")
            && let Ok(parsed) = PermissionMode::from_str(&pmode)
        {
            cfg.permission_mode = parsed;
        }
        if let Ok(val) = std::env::var("AGYRS_OMP_ISOLATE_GEMINI_DIR")
            && let Some(b) = parse_env_bool(&val)
        {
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
        self.idle_stall_timeout_secs = clamp_idle_stall_timeout_secs(self.idle_stall_timeout_secs);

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
        let email_changed_from_prev = acct.email.is_some() && email.is_some() && acct.email != email;
        if email.is_some() && acct.email != email {
            acct.email = email;
            changed = true;
            if email_changed_from_prev && tier_name.is_none() && acct.tier_name.is_some() {
                acct.tier_name = None;
            }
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

    /// Reload `config.json` from disk under an advisory file lock, apply `mutate`, persist
    /// atomically with `0o600` permissions, and update `self` with the latest merged state so
    /// concurrent CLI / OMP processes never silently overwrite each other's account changes.
    pub fn update_on_disk<T, F>(&mut self, mutate: F) -> Result<T>
    where
        F: FnOnce(&mut PluginConfig) -> Result<T>,
    {
        let _lock = ConfigFileLock::acquire()?;
        let path = config_path();
        let mut disk_cfg = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<PluginConfig>(&raw).unwrap_or_else(|_| self.clone()),
            Err(_) => self.clone(),
        };
        disk_cfg.normalize_accounts();
        let result = mutate(&mut disk_cfg)?;
        let body = serde_json::to_string_pretty(&disk_cfg)?;
        write_private_file_atomic(&path, body.as_bytes())
            .with_context(|| format!("failed to write config {}", path.display()))?;
        *self = disk_cfg;
        Ok(result)
    }

    pub fn resolve_agy_bin(&self) -> Result<PathBuf> {
        if let Some(explicit) = &self.agy_bin {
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
            // In bridged mode, only skip ACP permission prompts when `isolate_gemini_dir` is
            // enabled so our PreToolUse hook-guard is guaranteed to block native tools.
            GuardProfile::Bridged => self.isolate_gemini_dir,
            // ImageRunner enforces its reference-image `read_file` allowlist through ACP
            // `session/request_permission` (`force_ask`), so never bypass permission callbacks.
            GuardProfile::ImageRunner => false,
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn idle_stall_timeout_defaults_clamps_and_serializes_camel_case() {
        let cfg = PluginConfig::default();
        assert_eq!(cfg.idle_stall_timeout_secs, DEFAULT_IDLE_STALL_TIMEOUT_SECS);
        assert_eq!(clamp_idle_stall_timeout_secs(0), 0);
        assert_eq!(clamp_idle_stall_timeout_secs(1), 15);
        assert_eq!(clamp_idle_stall_timeout_secs(180), 180);
        assert_eq!(clamp_idle_stall_timeout_secs(9999), 3600);

        let val = serde_json::to_value(&cfg).unwrap();
        assert_eq!(val.get("idleStallTimeoutSecs").and_then(|v| v.as_u64()), Some(180));

        let parsed: PluginConfig = serde_json::from_str(r#"{"idleStallTimeoutSecs": 0}"#).unwrap();
        assert_eq!(parsed.idle_stall_timeout_secs, 0);

        let parsed_default: PluginConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed_default.idle_stall_timeout_secs, 180);
    }

    #[test]
    fn update_account_metadata_clears_stale_tier_when_email_changes() {
        let mut cfg = PluginConfig::default();
        assert!(cfg.update_account_metadata(
            "default",
            Some("alice@example.com".into()),
            Some("Google AI Ultra".into()),
        ));
        let acct = cfg.active_account_profile();
        assert_eq!(acct.email.as_deref(), Some("alice@example.com"));
        assert_eq!(acct.tier_name.as_deref(), Some("Google AI Ultra"));

        // Same email with tier=None keeps existing tier_name.
        assert!(!cfg.update_account_metadata(
            "default",
            Some("alice@example.com".into()),
            None,
        ));
        assert_eq!(
            cfg.active_account_profile().tier_name.as_deref(),
            Some("Google AI Ultra")
        );

        // Switching to a different email with tier=None clears stale tier_name.
        assert!(cfg.update_account_metadata(
            "default",
            Some("bob@example.com".into()),
            None,
        ));
        let acct = cfg.active_account_profile();
        assert_eq!(acct.email.as_deref(), Some("bob@example.com"));
        assert_eq!(acct.tier_name, None);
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

    #[test]
    fn app_data_dir_validation_blocks_traversal_and_reserved_names() {
        assert_eq!(
            validate_app_data_dir_name("antigravity-cli").unwrap(),
            "antigravity-cli"
        );
        assert!(validate_app_data_dir_name("").is_err());
        assert!(validate_app_data_dir_name("../escape").is_err());
        assert!(validate_app_data_dir_name("foo/bar").is_err());
        assert!(validate_app_data_dir_name("foo\\bar").is_err());
        assert!(validate_app_data_dir_name(".hidden").is_err());
        assert!(validate_app_data_dir_name("con").is_err());
        assert!(validate_app_data_dir_name("nul.cfg").is_err());
    }

    #[test]
    fn sync_isolated_token_files_mirrors_deletions_after_logout() {
        let base = std::env::temp_dir().join(format!("agyrs-sync-test-{}", uuid::Uuid::new_v4()));
        let home_app = base.join("home_app");
        let prof_app = base.join("prof_app");
        create_private_dir_all(&home_app).unwrap();
        let tok_src = home_app.join("antigravity-oauth-token-unified");
        let tok_dst = prof_app.join("antigravity-oauth-token-unified");
        write_private_file_atomic(&tok_src, b"dummy-token").unwrap();

        // Sync copies token into profile directory.
        sync_isolated_token_files(&home_app, &prof_app).unwrap();
        assert_eq!(std::fs::read(&tok_dst).unwrap(), b"dummy-token");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&home_app).unwrap().permissions().mode() & 0o777;
            let file_mode = std::fs::metadata(&tok_dst).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        // After logout deletes home token, sync must delete the stale profile copy too.
        std::fs::remove_file(&tok_src).unwrap();
        sync_isolated_token_files(&home_app, &prof_app).unwrap();
        assert!(!tok_dst.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn should_skip_agy_permissions_never_bypasses_image_runner_or_unisolated_bridged() {
        let mut cfg = PluginConfig::default();
        assert!(cfg.should_skip_agy_permissions(GuardProfile::Bridged));
        assert!(!cfg.should_skip_agy_permissions(GuardProfile::ImageRunner));

        cfg.isolate_gemini_dir = false;
        assert!(!cfg.should_skip_agy_permissions(GuardProfile::Bridged));
        assert!(!cfg.should_skip_agy_permissions(GuardProfile::ImageRunner));
    }
}
