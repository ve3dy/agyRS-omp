use crate::accounts::{AccountProfile, account_home_dir, account_root_dir, validate_account_id};
use crate::config::{GuardProfile, resolve_safe_app_data_dir, validate_app_data_dir_name};
use crate::fs_util::{
    copy_private_file, create_private_dir_all, is_fallback_eligible_rename_error,
    is_retryable_fs_error, read_file_with_retry, remove_dir_all_resilient, remove_file_resilient,
    rename_with_retry, state_dir, write_private_file_atomic,
};
use anyhow::{Context, Result};
use serde_json::json;
use std::path::{Path, PathBuf};

pub(crate) const ISOLATED_TOKEN_FILES: &[&str] = &[
    "antigravity-oauth-token-unified",
    "antigravity-oauth-token-unified-session",
    "cache/onboarding.json",
];

fn account_token_dirs(account_root: &Path, app_dir_name: &str) -> [PathBuf; 4] {
    [
        account_root.join("home").join(".gemini").join(app_dir_name),
        account_root.join("agy-gemini-bridged").join(app_dir_name),
        account_root.join("agy-gemini-native").join(app_dir_name),
        account_root.join("agy-gemini-image").join(app_dir_name),
    ]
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

fn copy_isolated_token_files(
    src_dir: &Path,
    dst_dir: &Path,
    overwrite: bool,
    mirror_deletions: bool,
) -> Result<()> {
    create_private_dir_all(dst_dir)?;
    for rel_file in ISOLATED_TOKEN_FILES {
        let src = src_dir.join(rel_file);
        let dst = dst_dir.join(rel_file);
        if src.is_file() {
            if overwrite || !dst.exists() {
                copy_private_file(&src, &dst)?;
            }
        } else if mirror_deletions && (dst.exists() || dst.symlink_metadata().is_ok()) {
            let _ = remove_file_resilient(&dst);
        }
    }
    Ok(())
}

/// Synchronize OAuth token files from `home_app_data` into `profile_app_data` (used on non-Unix
/// targets where symlinks may require elevated privileges). Crucially mirrors deletions: when a
/// token file is absent from `home_app_data` (e.g. after logout), any stale copy in
/// `profile_app_data` is deleted so logged-out credentials can never survive or resurrect.
#[cfg(any(not(unix), test))]
pub fn sync_isolated_token_files(home_app_data: &Path, profile_app_data: &Path) -> Result<()> {
    copy_isolated_token_files(home_app_data, profile_app_data, true, true)
}

pub(crate) fn purge_token_files_in_dir(dir: &Path, best_effort: bool) -> Result<()> {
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

fn purge_token_files_under_account_root(
    account_root: &Path,
    app_dir_name: &str,
    best_effort: bool,
) -> Result<()> {
    for dir in account_token_dirs(account_root, app_dir_name) {
        purge_token_files_in_dir(&dir, best_effort)?;
    }
    Ok(())
}

/// Purge all OAuth token/session files for an isolated account across its `home` directory AND all
/// profile `--gemini-dir` directories (`bridged`, `native`, `image`), ensuring logout/removal never
/// leaves stale credential copies behind on any platform (especially Windows).
pub fn purge_isolated_account_tokens(account_id: &str, app_data_dir: Option<&str>) -> Result<()> {
    let norm = validate_account_id(account_id)?;
    let app_dir_name = resolve_safe_app_data_dir(app_data_dir)?;
    purge_token_files_under_account_root(&account_root_dir(&norm), &app_dir_name, false)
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
                let _ = copy_isolated_token_files(&profile_app_data, &home_app_data, false, false);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_APP_DATA_DIR;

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
}
