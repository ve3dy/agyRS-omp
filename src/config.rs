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

const ISOLATED_TOKEN_FILES: &[&str] = &[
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

/// Create `path` (and any missing parents) with owner-only permissions (`0o700` on Unix),
/// propagating permission errors instead of ignoring them.
pub fn create_private_dir_all(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(path)
            .with_context(|| format!("failed to create private dir {}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to set 0700 permissions on {}", path.display()))?;

        // Tighten any intermediate directories created under `state_dir()` so ancestors are 0700 too.
        let root = state_dir();
        if path.starts_with(&root) {
            let mut cur = path;
            while cur != root {
                if let Some(parent) = cur.parent() {
                    if parent.starts_with(&root) {
                        let _ = std::fs::set_permissions(
                            parent,
                            std::fs::Permissions::from_mode(0o700),
                        );
                    }
                    cur = parent;
                } else {
                    break;
                }
            }
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
            .with_context(|| format!("failed to create private dir {}", path.display()))?;
    }
    Ok(())
}

fn is_retryable_fs_error(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::AlreadyExists
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32),
        // ERROR_LOCK_VIOLATION (33), ERROR_DIR_NOT_EMPTY (145), ERROR_ALREADY_EXISTS (183)
        if matches!(err.raw_os_error(), Some(5 | 32 | 33 | 145 | 183)) {
            return true;
        }
    }
    false
}

fn is_fallback_eligible_rename_error(err: &std::io::Error) -> bool {
    is_retryable_fs_error(err)
        || matches!(
            err.kind(),
            std::io::ErrorKind::CrossesDevices | std::io::ErrorKind::DirectoryNotEmpty
        )
}

fn make_owner_writable(path: &Path, meta: &std::fs::Metadata) {
    if meta.file_type().is_symlink() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        let required = if meta.is_dir() { 0o700 } else { 0o600 };
        if mode & required != required {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | required));
        }
    }
    #[cfg(not(unix))]
    #[allow(clippy::permissions_set_readonly_false)]
    {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
}

fn clear_readonly_attr(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        make_owner_writable(path, &meta);
    }
}

fn clear_readonly_recursive(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        make_owner_writable(path, &meta);
        if meta.is_dir()
            && !meta.file_type().is_symlink()
            && let Ok(entries) = std::fs::read_dir(path)
        {
            for entry in entries.flatten() {
                clear_readonly_recursive(&entry.path());
            }
        }
    }
}

fn read_file_with_retry(path: &Path) -> std::io::Result<Vec<u8>> {
    let first = std::fs::read(path);
    #[cfg(not(windows))]
    {
        first
    }
    #[cfg(windows)]
    {
        let mut last_err = match first {
            Ok(bytes) => return Ok(bytes),
            Err(err) if !is_retryable_fs_error(&err) => return Err(err),
            Err(err) => err,
        };
        for &delay_ms in &[25u64, 50, 100, 200] {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            match std::fs::read(path) {
                Ok(bytes) => return Ok(bytes),
                Err(err) => {
                    let retryable = is_retryable_fs_error(&err);
                    last_err = err;
                    if !retryable {
                        break;
                    }
                }
            }
        }
        Err(last_err)
    }
}

/// Rename a file or directory, retrying briefly on Windows for transient antivirus / indexer /
/// child-process handle teardown locks (`os error 5`, `32`, `33`, `145`, `183`).
pub fn rename_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    let first = std::fs::rename(src, dst);
    #[cfg(not(windows))]
    {
        first
    }
    #[cfg(windows)]
    {
        let mut last_err = match first {
            Ok(()) => return Ok(()),
            Err(err) if !is_retryable_fs_error(&err) => return Err(err),
            Err(err) => err,
        };
        clear_readonly_attr(dst);
        for &delay_ms in &[25u64, 50, 100, 200, 400] {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            match std::fs::rename(src, dst) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let retryable = is_retryable_fs_error(&err);
                    last_err = err;
                    if !retryable {
                        break;
                    }
                    clear_readonly_attr(dst);
                }
            }
        }
        Err(last_err)
    }
}

pub fn remove_file_resilient(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => return Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) if !is_retryable_fs_error(&err) => return Err(err),
        Err(_) => {}
    }

    clear_readonly_attr(path);

    #[cfg(windows)]
    let delays: &[u64] = &[25, 50, 100, 200];
    #[cfg(not(windows))]
    let delays: &[u64] = &[0];

    let mut last_err = None;
    for &delay_ms in delays {
        if delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                let retryable = is_retryable_fs_error(&err);
                last_err = Some(err);
                if !retryable {
                    break;
                }
                clear_readonly_attr(path);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("failed to remove file")))
}

/// Remove a directory tree, clearing read-only attributes and retrying briefly on Windows for
/// transient handle locks. Returns `Ok(())` if `path` does not exist.
pub fn remove_dir_all_resilient(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => return Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) if !is_retryable_fs_error(&err) => return Err(err),
        Err(_) => {}
    }

    clear_readonly_recursive(path);

    #[cfg(windows)]
    let delays: &[u64] = &[25, 50, 100, 200, 400];
    #[cfg(not(windows))]
    let delays: &[u64] = &[0];

    let mut last_err = None;
    for &delay_ms in delays {
        if delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
        match std::fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                let retryable = is_retryable_fs_error(&err);
                last_err = Some(err);
                if !retryable {
                    break;
                }
                clear_readonly_recursive(path);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("failed to remove directory")))
}

fn purge_token_files_in_dir(dir: &Path, best_effort: bool) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for rel_file in ISOLATED_TOKEN_FILES {
        let target = dir.join(rel_file);
        if let Ok(meta) = std::fs::symlink_metadata(&target)
            && !meta.is_dir()
            && let Err(err) = remove_file_resilient(&target)
            && !best_effort
        {
            return Err(err)
                .with_context(|| format!("failed to remove token file {}", target.display()));
        }
    }
    Ok(())
}

fn purge_token_files_under_account_root(account_root: &Path, app_dir_name: &str, best_effort: bool) -> Result<()> {
    let dirs_to_clean = [
        account_root.join("home").join(".gemini").join(app_dir_name),
        account_root.join("agy-gemini-bridged").join(app_dir_name),
        account_root.join("agy-gemini-native").join(app_dir_name),
        account_root.join("agy-gemini-image").join(app_dir_name),
    ];
    for dir in dirs_to_clean {
        purge_token_files_in_dir(&dir, best_effort)?;
    }
    Ok(())
}

/// Copy a freshly authenticated staging account directory into `final_root` when an atomic
/// directory rename is blocked (e.g. on Windows when a browser helper, antivirus scanner, or
/// child process holds an open handle inside `staging_root`, causing `Access is denied (os error 5)`).
fn copy_staged_account_dir(
    staging_root: &Path,
    final_root: &Path,
    app_dir_name: &str,
) -> Result<()> {
    let final_existed = final_root.exists();
    if final_existed {
        // Ensure no stale credentials survive if a locked unowned directory remained at `final_root`.
        purge_token_files_under_account_root(final_root, app_dir_name, false)?;
    }

    let copy_result = (|| -> Result<()> {
        create_private_dir_all(final_root)?;

        let src_gemini = staging_root.join("home").join(".gemini");
        let src_app_data = src_gemini.join(app_dir_name);
        let dst_app_data = final_root.join("home").join(".gemini").join(app_dir_name);

        // 1. Copy critical OAuth token files first; any error here must fail the promotion.
        let mut copied_critical = std::collections::HashSet::new();
        let mut copied_tokens = 0usize;
        for rel_file in ISOLATED_TOKEN_FILES {
            let src = src_app_data.join(rel_file);
            if let Ok(meta) = std::fs::symlink_metadata(&src)
                && meta.is_file()
            {
                let dst = dst_app_data.join(rel_file);
                copy_private_file(&src, &dst)?;
                copied_critical.insert(src);
                copied_tokens += 1;
            }
        }

        // 2. Recursively copy remaining regular files (skipping symlinks so Windows never needs
        //    symlink privileges and we never follow links outside `staging_root`). Locked
        //    non-token auxiliary files (e.g. browser/AppData/log handles) are skipped on read
        //    error; destination write errors always propagate.
        let mut copied_other = 0usize;
        let mut copied_in_app_data = copied_tokens;
        let mut stack = vec![(staging_root.to_path_buf(), final_root.to_path_buf())];

        while let Some((src_dir, dst_dir)) = stack.pop() {
            let entries = match std::fs::read_dir(&src_dir) {
                Ok(e) => e,
                Err(err)
                    if is_retryable_fs_error(&err) && !src_dir.starts_with(&src_gemini) =>
                {
                    tracing::warn!(
                        "Skipping locked staging directory {} during fallback copy: {err}",
                        src_dir.display()
                    );
                    continue;
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("failed to read staging directory {}", src_dir.display())
                    });
                }
            };

            for entry in entries {
                let entry = match entry {
                    Ok(e) => e,
                    Err(err) if is_retryable_fs_error(&err) => continue,
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!("failed to inspect entry in {}", src_dir.display())
                        });
                    }
                };
                let src_path = entry.path();
                if copied_critical.contains(&src_path) {
                    continue;
                }
                let Ok(meta) = std::fs::symlink_metadata(&src_path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                let dst_path = dst_dir.join(entry.file_name());
                if meta.is_dir() {
                    create_private_dir_all(&dst_path)?;
                    stack.push((src_path, dst_path));
                } else if meta.is_file() {
                    let bytes = match read_file_with_retry(&src_path) {
                        Ok(b) => b,
                        Err(err) if is_retryable_fs_error(&err) => {
                            tracing::warn!(
                                "Skipping locked non-token file {} during fallback copy: {err}",
                                src_path.display()
                            );
                            continue;
                        }
                        Err(err) => {
                            return Err(err).with_context(|| {
                                format!("failed to read staging file {}", src_path.display())
                            });
                        }
                    };
                    write_private_file_atomic(&dst_path, &bytes).with_context(|| {
                        format!("failed to copy staging file into {}", dst_path.display())
                    })?;
                    copied_other += 1;
                    if src_path.starts_with(&src_app_data) {
                        copied_in_app_data += 1;
                    }
                }
            }
        }

        if src_app_data.is_dir() && copied_in_app_data == 0 {
            anyhow::bail!(
                "no credential files could be copied from {}",
                src_app_data.display()
            );
        }
        if copied_tokens == 0 && copied_other == 0 {
            anyhow::bail!(
                "no files could be copied from staging directory {}",
                staging_root.display()
            );
        }
        Ok(())
    })();

    if let Err(err) = copy_result {
        if !final_existed {
            let _ = remove_dir_all_resilient(final_root);
        }
        return Err(err);
    }

    // Best-effort strip OAuth tokens from the old staging dir and try removing it once; if a
    // process still holds a handle inside `staging_root`, `sweep_stale_pending_account_dirs()`
    // will clean up the leftover `.pending-*` directory later.
    let _ = purge_token_files_in_dir(
        &staging_root.join("home").join(".gemini").join(app_dir_name),
        true,
    );
    let _ = std::fs::remove_dir_all(staging_root);
    Ok(())
}

/// Promote a freshly authenticated staging account directory (`.pending-<uuid>`) into its final
/// `accounts/<id>` directory.
///
/// Clears any stale unowned directory at `final_root`, attempts an atomic rename (retrying briefly
/// on Windows for transient AV/indexer/process-teardown locks), and falls back to copying the
/// staging contents when directory rename is blocked by an open handle (`os error 5`) or crosses
/// filesystems.
pub fn move_staged_account_dir(
    staging_root: &Path,
    final_root: &Path,
    app_data_dir: Option<&str>,
) -> Result<()> {
    let app_dir_name = resolve_safe_app_data_dir(app_data_dir)?;

    if final_root.exists()
        && let Err(rm_err) = remove_dir_all_resilient(final_root)
    {
        // Try moving a locked stale directory aside so an atomic rename can still succeed.
        let moved_aside = final_root.parent().is_some_and(|parent| {
            let stale_tmp = parent.join(format!(
                ".pending-stale-{}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::rename(final_root, &stale_tmp).is_ok()
        });
        if !moved_aside && !is_fallback_eligible_rename_error(&rm_err) {
            return Err(rm_err).with_context(|| {
                format!(
                    "failed to clear stale unowned directory {}",
                    final_root.display()
                )
            });
        }
    }

    let rename_err = match rename_with_retry(staging_root, final_root) {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };

    if !is_fallback_eligible_rename_error(&rename_err) {
        return Err(rename_err).with_context(|| {
            format!(
                "failed to move authenticated account dir to {}",
                final_root.display()
            )
        });
    }

    tracing::warn!(
        "Directory rename {} -> {} failed ({rename_err}); falling back to copy promotion",
        staging_root.display(),
        final_root.display()
    );
    copy_staged_account_dir(staging_root, final_root, &app_dir_name).with_context(|| {
        format!(
            "failed to move authenticated account dir to {} (rename failed: {rename_err})",
            final_root.display()
        )
    })
}

/// Copy a sensitive file while enforcing owner-only (`0o600` on Unix) permissions on the destination.
fn copy_private_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        create_private_dir_all(parent)?;
    }
    let bytes = read_file_with_retry(src)
        .with_context(|| format!("failed to read sensitive file {}", src.display()))?;
    write_private_file_atomic(dst, &bytes)
}

/// Atomically write a file by writing to a sibling temp file and renaming into place,
/// preventing corruption when multiple OMP sessions run concurrently.
pub fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_file_atomic_with_mode(path, bytes, false)
}

/// Atomically write a sensitive file with owner-only permissions (`0o600` on Unix) at creation time.
pub fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_file_atomic_with_mode(path, bytes, true)
}

fn write_file_atomic_with_mode(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        if private {
            create_private_dir_all(parent)?;
        } else {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create dir {}", parent.display()))?;
        }
    }
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state"),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = path.with_file_name(tmp_name);

    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp_path)
            .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
        if let Err(err) = f.write_all(bytes) {
            drop(f);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err)
                .with_context(|| format!("failed to write temp file {}", tmp_path.display()));
        }
    }

    if let Err(err) = rename_with_retry(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("failed to rename into {}", path.display()));
    }
    Ok(())
}

/// Acquire a short-lived advisory lockfile around `config.json` read-modify-write cycles so
/// concurrent CLI and OMP sidecar writes cannot clobber each other's account changes.
struct ConfigFileLock {
    path: PathBuf,
}

impl ConfigFileLock {
    fn acquire() -> Result<Self> {
        let dir = state_dir();
        create_private_dir_all(&dir)?;
        let lock_path = dir.join(".config.lock");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);

        loop {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&lock_path) {
                Ok(_) => return Ok(Self { path: lock_path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Recover stale lock files left by a crashed process (>15s old).
                    if let Ok(meta) = std::fs::metadata(&lock_path)
                        && let Ok(modified) = meta.modified()
                        && modified.elapsed().unwrap_or_default()
                            > std::time::Duration::from_secs(15)
                    {
                        let _ = std::fs::remove_file(&lock_path);
                        continue;
                    }
                    if std::time::Instant::now() >= deadline {
                        // Last-resort stale override rather than deadlocking user config saves.
                        let _ = std::fs::remove_file(&lock_path);
                        continue;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed to acquire config lock {}", lock_path.display()));
                }
            }
        }
    }
}

impl Drop for ConfigFileLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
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
            let exe = std::env::current_exe().context("failed to resolve agyrs-omp executable path")?;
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
            let _ = remove_file_resilient(&dst);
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
                if std::fs::read_link(&profile_app_data).ok().as_deref() == Some(rel_target.as_path())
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
        write_private_file_atomic(&models_cache_path(), body.as_bytes())?;
        Ok(())
    }
}

pub fn default_fallback_models() -> Vec<DiscoveredModel> {
    vec![
        DiscoveredModel {
            id: "gemini-4-neon".into(),
            name: "Gemini Neon".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            default_effort: Some("high".into()),
            context_window: 1_048_576,
            max_tokens: 65_536,
            reasoning: true,
            supports_images: true,
        },
        DiscoveredModel {
            id: "gemini-4-carbon".into(),
            name: "Gemini Carbon".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into()],
            default_effort: Some("high".into()),
            context_window: 1_048_576,
            max_tokens: 65_536,
            reasoning: true,
            supports_images: true,
        },
        DiscoveredModel {
            id: "gemini-helium".into(),
            name: "Gemini Helium".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            default_effort: Some("high".into()),
            context_window: 1_048_576,
            max_tokens: 65_536,
            reasoning: true,
            supports_images: true,
        },
        DiscoveredModel {
            id: "gemini-4-hydrogen".into(),
            name: "Gemini Hydrogen".into(),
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

    // If `thought_level` configOption reports a current value or options, capture them too.
    let active_model_base = session
        .config_options
        .iter()
        .find(|c| c.id == "model")
        .and_then(|c| c.current_value.clone());
    let thought_cfg_opt = session
        .config_options
        .iter()
        .find(|c| c.id == "thought_level");
    let active_thought = thought_cfg_opt.and_then(|c| c.current_value.clone());
    let fallback_thought_efforts: Vec<String> = thought_cfg_opt
        .map(|c| {
            let mut vals: Vec<String> = c
                .options
                .iter()
                .map(|o| o.value.trim().to_ascii_lowercase())
                .filter(|v| !v.is_empty())
                .collect();
            vals.sort_by_key(|e| {
                effort_order
                    .iter()
                    .position(|k| k == e)
                    .unwrap_or(usize::MAX)
            });
            vals.dedup();
            vals
        })
        .unwrap_or_default();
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
            let mut efforts = efforts_by_base.remove(&opt.value).unwrap_or_default();
            if efforts.is_empty() && !fallback_thought_efforts.is_empty() {
                efforts = fallback_thought_efforts.clone();
            }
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
    } else if let Some(models_info) = &session.models {
        for m in &models_info.available_models {
            let (ctx_win, max_tok) = infer_context_and_max_tokens(&m.model_id);
            let efforts = fallback_thought_efforts.clone();
            let default_effort = if efforts.iter().any(|e| e == "high") {
                Some("high".to_string())
            } else if efforts.iter().any(|e| e == "medium") {
                Some("medium".to_string())
            } else {
                efforts.last().cloned()
            };
            discovered.push(DiscoveredModel {
                id: m.model_id.clone(),
                name: m.name.clone(),
                efforts,
                default_effort,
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
    const STANDARD_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh"];

    let model = models.iter().find(|m| m.id == model_id);
    let model_efforts: Vec<&str> = model
        .map(|m| m.efforts.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let supported: &[&str] = if model_efforts.is_empty() {
        STANDARD_EFFORTS
    } else {
        &model_efforts
    };

    if disable_reasoning {
        return Some(supported[0].to_string());
    }
    let req = match requested {
        Some(r) if !r.trim().is_empty() => r.trim().to_ascii_lowercase(),
        _ => {
            return model
                .and_then(|m| m.default_effort.clone())
                .or_else(|| {
                    if model_efforts.is_empty() {
                        None
                    } else {
                        supported.last().map(|s| (*s).to_string())
                    }
                });
        }
    };

    if let Some(exact) = supported.iter().find(|e| **e == req) {
        return Some((*exact).to_string());
    }

    match req.as_str() {
        "off" | "none" | "minimal" => Some(supported[0].to_string()),
        "auto" | "persistent" => model
            .and_then(|m| m.default_effort.clone())
            .or_else(|| supported.iter().find(|e| **e == "high").map(|s| (*s).to_string()))
            .or_else(|| supported.last().map(|s| (*s).to_string())),
        "xhigh" | "max" => supported
            .iter()
            .find(|e| **e == "xhigh")
            .or_else(|| supported.iter().find(|e| **e == "high"))
            .or_else(|| supported.last())
            .map(|s| (*s).to_string()),
        _ => supported
            .iter()
            .find(|e| **e == "high")
            .or_else(|| supported.last())
            .map(|s| (*s).to_string()),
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
    fn build_models_cache_uses_thought_level_options_as_fallback_efforts() {
        let session = SessionNewResult {
            session_id: "s2".into(),
            models: None,
            modes: None,
            config_options: vec![
                ConfigOption {
                    id: "model".into(),
                    name: "Model".into(),
                    category: Some("model".into()),
                    kind: Some("select".into()),
                    current_value: Some("gemini-5-next".into()),
                    options: vec![ConfigSelectOption {
                        value: "gemini-5-next".into(),
                        name: "Gemini 5 Next".into(),
                        description: None,
                    }],
                },
                ConfigOption {
                    id: "thought_level".into(),
                    name: "Thought Level".into(),
                    category: Some("thought_level".into()),
                    kind: Some("select".into()),
                    current_value: Some("medium".into()),
                    options: vec![
                        ConfigSelectOption {
                            value: "high".into(),
                            name: "High".into(),
                            description: None,
                        },
                        ConfigSelectOption {
                            value: "low".into(),
                            name: "Low".into(),
                            description: None,
                        },
                        ConfigSelectOption {
                            value: "medium".into(),
                            name: "Medium".into(),
                            description: None,
                        },
                    ],
                },
            ],
            meta: None,
        };

        let cache = build_models_cache(&session, Some("1.6.0".into()));
        let model = cache.models.iter().find(|m| m.id == "gemini-5-next").unwrap();
        assert_eq!(model.efforts, vec!["low", "medium", "high"]);
        assert_eq!(model.default_effort.as_deref(), Some("medium"));
    }

    #[test]
    fn resolve_effort_validates_standard_levels_for_uncached_model() {
        let models = default_fallback_models();
        assert_eq!(
            resolve_effort(&models, "brand-new-model", Some("medium"), false).as_deref(),
            Some("medium")
        );
        assert_eq!(
            resolve_effort(&models, "brand-new-model", Some("max"), false).as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            resolve_effort(&models, "brand-new-model", Some("off"), false).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_effort(&models, "brand-new-model", None, false),
            None
        );
        assert_eq!(
            resolve_effort(&models, "brand-new-model", None, true).as_deref(),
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

    #[test]
    fn move_staged_account_dir_renames_and_clears_stale_target() {
        let base = std::env::temp_dir().join(format!("agyrs-stage-rename-{}", uuid::Uuid::new_v4()));
        let staging = base.join(".pending-test");
        let final_root = base.join("burlama6");
        let staging_token = staging
            .join("home")
            .join(".gemini")
            .join(DEFAULT_APP_DATA_DIR)
            .join("antigravity-oauth-token-unified");
        write_private_file_atomic(&staging_token, b"fresh-token").unwrap();

        // Seed a stale unowned directory with a read-only file inside.
        let stale_file = final_root.join("stale.txt");
        write_private_file_atomic(&stale_file, b"old-data").unwrap();
        let mut perms = std::fs::metadata(&stale_file).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&stale_file, perms).unwrap();

        move_staged_account_dir(&staging, &final_root, None).unwrap();

        assert!(!staging.exists());
        assert!(!final_root.join("stale.txt").exists());
        let promoted_token = final_root
            .join("home")
            .join(".gemini")
            .join(DEFAULT_APP_DATA_DIR)
            .join("antigravity-oauth-token-unified");
        assert_eq!(std::fs::read(&promoted_token).unwrap(), b"fresh-token");

        let _ = remove_dir_all_resilient(&base);
    }

    #[test]
    fn copy_staged_account_dir_fallback_copies_tokens_skips_symlinks_and_purges_stale_tokens() {
        let base = std::env::temp_dir().join(format!("agyrs-stage-copy-{}", uuid::Uuid::new_v4()));
        let staging = base.join(".pending-locked");
        let final_root = base.join("burlama6");
        let src_app = staging
            .join("home")
            .join(".gemini")
            .join(DEFAULT_APP_DATA_DIR);
        let dst_app = final_root
            .join("home")
            .join(".gemini")
            .join(DEFAULT_APP_DATA_DIR);

        write_private_file_atomic(
            &src_app.join("antigravity-oauth-token-unified"),
            b"new-oauth-token",
        )
        .unwrap();
        write_private_file_atomic(&src_app.join("cache").join("onboarding.json"), b"{\"ok\":true}")
            .unwrap();
        write_private_file_atomic(&src_app.join("installation_id"), b"inst-123").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                "log/cli-20261218.log",
                src_app.join("cli.log"),
            )
            .unwrap();
        }

        // Pre-populate `final_root` with a stale session token that does NOT exist in `staging`
        // to verify fallback copy purges stale credentials first.
        write_private_file_atomic(
            &dst_app.join("antigravity-oauth-token-unified-session"),
            b"stale-session",
        )
        .unwrap();

        copy_staged_account_dir(&staging, &final_root, DEFAULT_APP_DATA_DIR).unwrap();

        assert_eq!(
            std::fs::read(dst_app.join("antigravity-oauth-token-unified")).unwrap(),
            b"new-oauth-token"
        );
        assert_eq!(
            std::fs::read(dst_app.join("cache").join("onboarding.json")).unwrap(),
            b"{\"ok\":true}"
        );
        assert_eq!(
            std::fs::read(dst_app.join("installation_id")).unwrap(),
            b"inst-123"
        );
        // Stale token must have been purged, and symlinks must not be copied.
        assert!(!dst_app.join("antigravity-oauth-token-unified-session").exists());
        assert!(std::fs::symlink_metadata(dst_app.join("cli.log")).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dst_app.join("antigravity-oauth-token-unified"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = remove_dir_all_resilient(&base);
    }

    #[test]
    fn remove_dir_all_resilient_deletes_readonly_tree_and_ignores_missing() {
        let base = std::env::temp_dir().join(format!("agyrs-rm-ro-{}", uuid::Uuid::new_v4()));
        let nested = base.join("sub").join("readonly.txt");
        write_private_file_atomic(&nested, b"locked-ro").unwrap();
        let mut perms = std::fs::metadata(&nested).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&nested, perms).unwrap();

        remove_dir_all_resilient(&base).unwrap();
        assert!(!base.exists());
        // Calling again on a non-existent path must succeed cleanly.
        remove_dir_all_resilient(&base).unwrap();
    }
}
