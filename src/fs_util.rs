use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

pub(crate) const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

#[cfg(windows)]
const CANONICAL_BIN_NAME: &str = "agyrs-omp.exe";
#[cfg(not(windows))]
const CANONICAL_BIN_NAME: &str = "agyrs-omp";

/// Normalize an executable path returned by `std::env::current_exe()` so that after an in-place
/// self-update (or external installer swap) while the sidecar is still running, hooks and follow-up
/// updates target the live `agyrs-omp` binary rather than a renamed/unlinked `.agyrs-omp-backup-*`,
/// `.exe.old-*`, or ` (deleted)` path.
pub(crate) fn normalize_live_executable_path(exe: &Path) -> PathBuf {
    let raw = exe.to_string_lossy();
    let stripped_path = match raw.strip_suffix(" (deleted)") {
        Some(prefix) => PathBuf::from(prefix),
        None => exe.to_path_buf(),
    };

    let file_name = stripped_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let is_updater_backup = file_name.starts_with(".agyrs-omp-backup-")
        || file_name.starts_with("agyrs-omp.exe.old")
        || file_name.starts_with("agyrs-omp.old");

    if (is_updater_backup || !stripped_path.is_file())
        && let Some(parent) = stripped_path.parent()
    {
        let canonical = parent.join(CANONICAL_BIN_NAME);
        if canonical.is_file() {
            return canonical;
        }
    }

    if stripped_path.exists() {
        stripped_path
    } else {
        exe.to_path_buf()
    }
}

pub(crate) fn resolve_live_executable_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("failed to resolve agyrs-omp executable path")?;
    Ok(normalize_live_executable_path(&exe))
}

pub(crate) fn is_executable(path: &Path) -> bool {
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

pub fn state_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("AGYRS_OMP_STATE_DIR")
        && !override_dir.trim().is_empty()
    {
        return PathBuf::from(override_dir);
    }
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".omp").join("agent").join("agyrs-omp")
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

pub(crate) fn is_retryable_fs_error(err: &std::io::Error) -> bool {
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

pub(crate) fn is_fallback_eligible_rename_error(err: &std::io::Error) -> bool {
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

fn retry_fs_op<T, F, R>(
    delays_ms: &[u64],
    mut op: F,
    mut on_retry: R,
) -> std::io::Result<T>
where
    F: FnMut() -> std::io::Result<T>,
    R: FnMut(),
{
    let mut last_err = match op() {
        Ok(val) => return Ok(val),
        Err(err) if !is_retryable_fs_error(&err) => return Err(err),
        Err(err) => err,
    };
    for &delay_ms in delays_ms {
        on_retry();
        if delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
        match op() {
            Ok(val) => return Ok(val),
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

pub(crate) fn read_file_with_retry(path: &Path) -> std::io::Result<Vec<u8>> {
    #[cfg(windows)]
    let delays: &[u64] = &[25, 50, 100, 200];
    #[cfg(not(windows))]
    let delays: &[u64] = &[];

    retry_fs_op(delays, || std::fs::read(path), || {})
}

/// Rename a file or directory, retrying briefly on Windows for transient antivirus / indexer /
/// child-process handle teardown locks (`os error 5`, `32`, `33`, `145`, `183`).
pub fn rename_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    let delays: &[u64] = &[25, 50, 100, 200, 400];
    #[cfg(not(windows))]
    let delays: &[u64] = &[];

    retry_fs_op(
        delays,
        || std::fs::rename(src, dst),
        || clear_readonly_attr(dst),
    )
}

pub fn remove_file_resilient(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    let delays: &[u64] = &[25, 50, 100, 200];
    #[cfg(not(windows))]
    let delays: &[u64] = &[0];

    retry_fs_op(
        delays,
        || match std::fs::remove_file(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
        || clear_readonly_attr(path),
    )
}

/// Remove a directory tree, clearing read-only attributes and retrying briefly on Windows for
/// transient handle locks. Returns `Ok(())` if `path` does not exist.
pub fn remove_dir_all_resilient(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    let delays: &[u64] = &[25, 50, 100, 200, 400];
    #[cfg(not(windows))]
    let delays: &[u64] = &[0];

    retry_fs_op(
        delays,
        || match std::fs::remove_dir_all(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
        || clear_readonly_recursive(path),
    )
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

    #[test]
    fn normalize_live_executable_path_recovers_after_self_update_swap() {
        let base = std::env::temp_dir().join(format!("agyrs-live-exe-{}", uuid::Uuid::new_v4()));
        let bin_dir = base.join("bin");
        let live_bin = bin_dir.join(CANONICAL_BIN_NAME);
        write_private_file_atomic(&live_bin, b"new-binary").unwrap();

        // Linux /proc/self/exe after backup rename + unlink:
        let linux_deleted = bin_dir.join(".agyrs-omp-backup-abc123 (deleted)");
        assert_eq!(normalize_live_executable_path(&linux_deleted), live_bin);

        // macOS F_GETPATH / renamed backup still present on disk:
        let mac_backup = bin_dir.join(".agyrs-omp-backup-abc123");
        write_private_file_atomic(&mac_backup, b"old-binary").unwrap();
        assert_eq!(normalize_live_executable_path(&mac_backup), live_bin);

        // Windows side-by-side .old-* backup still present on disk:
        let win_backup = bin_dir.join("agyrs-omp.exe.old-abc123");
        write_private_file_atomic(&win_backup, b"old-win-binary").unwrap();
        assert_eq!(normalize_live_executable_path(&win_backup), live_bin);

        // Direct unlinked canonical path (`bin/agyrs-omp (deleted)`):
        let direct_deleted = PathBuf::from(format!("{} (deleted)", live_bin.display()));
        assert_eq!(normalize_live_executable_path(&direct_deleted), live_bin);

        // Normal custom-named executable is left untouched when it exists:
        let custom = bin_dir.join("custom-test-bin");
        write_private_file_atomic(&custom, b"custom").unwrap();
        assert_eq!(normalize_live_executable_path(&custom), custom);

        let _ = remove_dir_all_resilient(&base);
    }
}
