use crate::config::{ISOLATED_TOKEN_FILES, resolve_safe_app_data_dir, state_dir};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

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
pub(crate) fn copy_private_file(src: &Path, dst: &Path) -> Result<()> {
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
pub struct ConfigFileLock {
    path: PathBuf,
}

impl ConfigFileLock {
    pub fn acquire() -> Result<Self> {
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
                    return Err(err).with_context(|| {
                        format!("failed to acquire config lock {}", lock_path.display())
                    });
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_APP_DATA_DIR;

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
