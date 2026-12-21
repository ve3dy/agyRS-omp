use crate::config::{now_ms, update_check_path};
use crate::fs_util::{
    create_private_dir_all, remove_dir_all_resilient, remove_file_resilient, rename_with_retry,
    resolve_live_executable_path, state_dir, write_file_atomic, write_private_file_atomic,
};
use anyhow::{Context, Result};
use axum::body::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{debug, info, warn};

pub const GITHUB_REPO: &str = "ve3dy/agyRS-omp";
/// Short burst-dedup window so back-to-back startup + doctor calls don't double-hit GitHub,
/// while every fresh OMP launch checks immediately via ETag (`If-None-Match`, 0 rate-limit cost on 304).
const UPDATE_CHECK_MIN_INTERVAL_MS: u64 = 60 * 1000;
const UPDATE_LOCK_STALE_SECS: u64 = 300;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_BINARY_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PACKAGE_JSON_BYTES: u64 = 1024 * 1024;
const MAX_PLUGIN_FILE_BYTES: u64 = 4 * 1024 * 1024;

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseAssetInfo {
    pub name: String,
    pub download_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub release_url: Option<String>,
    pub checked_at_ms: u64,
    #[serde(default)]
    pub assets: Vec<ReleaseAssetInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundUpdateOutcome {
    /// A newer release was downloaded, verified, and atomically installed in the background.
    Updated {
        current_version: String,
        latest_version: String,
        message: String,
    },
    /// A newer release exists, but background auto-install was skipped or unavailable
    /// (e.g., running from a git source checkout, `auto_update = false`, or missing asset).
    Available {
        current_version: String,
        latest_version: String,
        message: String,
    },
}

/// Non-blocking cross-process lockfile so concurrent OMP launches never race two downloads
/// or two binary/plugin swaps at the same time.
struct UpdateFileLock {
    path: PathBuf,
}

impl UpdateFileLock {
    fn try_acquire() -> Option<Self> {
        let dir = state_dir();
        create_private_dir_all(&dir).ok()?;
        let lock_path = dir.join(".update.lock");

        for _ in 0..2 {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&lock_path) {
                Ok(_) => return Some(Self { path: lock_path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    if let Ok(meta) = std::fs::metadata(&lock_path)
                        && let Ok(modified) = meta.modified()
                        && modified.elapsed().unwrap_or_default()
                            > Duration::from_secs(UPDATE_LOCK_STALE_SECS)
                    {
                        let _ = std::fs::remove_file(&lock_path);
                        continue;
                    }
                    return None;
                }
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for UpdateFileLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateApplyResult {
    pub updated: bool,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub method: String,
    pub restart_required: bool,
    pub message: String,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Deserialize)]
struct PackageJsonManifest {
    #[serde(default)]
    files: Vec<String>,
}

#[derive(Debug)]
pub struct ExtractedReleaseBundle {
    pub binary: Vec<u8>,
    pub package_json: Bytes,
    pub plugin_files: Vec<(String, Bytes)>,
}

pub fn platform_asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("agyrs-omp-darwin-arm64.tar.gz"),
        ("macos", "x86_64") => Some("agyrs-omp-darwin-x64.tar.gz"),
        ("linux", "x86_64") => Some("agyrs-omp-linux-x64.tar.gz"),
        ("linux", "aarch64") => Some("agyrs-omp-linux-arm64.tar.gz"),
        ("windows", "x86_64") => Some("agyrs-omp-windows-x64.zip"),
        _ => None,
    }
}

pub fn compare_semver(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    fn parse(raw: &str) -> ((u64, u64, u64), Option<&str>) {
        let stripped = raw.trim().trim_start_matches(['v', 'V']);
        let without_build = stripped.split_once('+').map(|(s, _)| s).unwrap_or(stripped);
        let (core, pre) = match without_build.split_once('-') {
            Some((c, p)) if !p.is_empty() => (c, Some(p)),
            Some((c, _)) => (c, None),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let minor = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let patch = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        ((major, minor, patch), pre)
    }

    let (core_a, pre_a) = parse(a);
    let (core_b, pre_b) = parse(b);
    match core_a.cmp(&core_b) {
        Ordering::Equal => match (pre_a, pre_b) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(pa), Some(pb)) => {
                let mut ita = pa.split('.');
                let mut itb = pb.split('.');
                loop {
                    match (ita.next(), itb.next()) {
                        (None, None) => return Ordering::Equal,
                        (None, Some(_)) => return Ordering::Less,
                        (Some(_), None) => return Ordering::Greater,
                        (Some(ia), Some(ib)) => {
                            let ord = match (ia.parse::<u64>(), ib.parse::<u64>()) {
                                (Ok(na), Ok(nb)) => na.cmp(&nb),
                                (Ok(_), Err(_)) => Ordering::Less,
                                (Err(_), Ok(_)) => Ordering::Greater,
                                (Err(_), Err(_)) => ia.cmp(ib),
                            };
                            if ord != Ordering::Equal {
                                return ord;
                            }
                        }
                    }
                }
            }
        },
        other => other,
    }
}

fn load_cached_check() -> Option<UpdateCheckResult> {
    let raw = std::fs::read_to_string(update_check_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_cached_check(res: &UpdateCheckResult) {
    if let Ok(body) = serde_json::to_string_pretty(res) {
        let _ = write_private_file_atomic(&update_check_path(), body.as_bytes());
    }
}

fn github_token() -> Option<String> {
    std::env::var("AGYRS_OMP_GITHUB_TOKEN")
        .or_else(|_| std::env::var("GITHUB_TOKEN"))
        .or_else(|_| std::env::var("GH_TOKEN"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

const ALLOWED_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "raw.githubusercontent.com",
];

/// Ensure a release asset download URL uses HTTPS on an allowlisted GitHub download host with no
/// embedded credentials so ambient tokens or downloads can never be redirected to untrusted hosts.
pub fn validate_github_download_url(raw: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw)
        .with_context(|| format!("invalid release download URL '{raw}'"))?;
    if url.scheme() != "https" {
        anyhow::bail!("refusing non-HTTPS release download URL: {raw}");
    }
    if !url.username().is_empty() || url.password().is_some() {
        anyhow::bail!("refusing release download URL with embedded credentials");
    }
    let host = url
        .host_str()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !ALLOWED_DOWNLOAD_HOSTS.contains(&host.as_str()) {
        anyhow::bail!("refusing release download from untrusted host '{host}'");
    }
    Ok(url)
}

/// Authenticated HTTP client scoped strictly to `https://api.github.com` metadata requests.
fn github_api_client(timeout: Duration) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .user_agent(format!("agyrs-omp/{}", current_version()));
    if let Some(token) = github_token() {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Ok(mut val) = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")) {
            val.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, val);
            builder = builder.default_headers(headers);
        }
    }
    builder.build().context("failed to build GitHub API HTTP client")
}

/// Unauthenticated HTTP client for public release asset downloads so ambient `GITHUB_TOKEN` /
/// `GH_TOKEN` credentials are never transmitted to asset hosts or redirect targets.
fn download_client(timeout: Duration) -> Result<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        match validate_github_download_url(attempt.url().as_str()) {
            Ok(_) => attempt.follow(),
            Err(err) => attempt.error(err.to_string()),
        }
    });
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(policy)
        .user_agent(format!("agyrs-omp/{}", current_version()))
        .build()
        .context("failed to build download HTTP client")
}

fn refresh_cached_for_current_version(
    mut cached: UpdateCheckResult,
    now: u64,
    current_ver: &str,
) -> UpdateCheckResult {
    cached.current_version = current_ver.to_string();
    cached.update_available = cached
        .latest_version
        .as_deref()
        .is_some_and(|v| compare_semver(v, current_ver) == std::cmp::Ordering::Greater);
    if cached
        .installed_version
        .as_deref()
        .is_some_and(|v| compare_semver(v, current_ver) != std::cmp::Ordering::Greater)
    {
        cached.installed_version = None;
    }
    cached.checked_at_ms = now;
    cached
}

fn cache_is_within_burst_window(
    cached: &UpdateCheckResult,
    now: u64,
    current_ver: &str,
) -> bool {
    cached.current_version == current_ver
        && now.saturating_sub(cached.checked_at_ms) < UPDATE_CHECK_MIN_INTERVAL_MS
}

/// Check GitHub Releases for a newer version of `agyrs-omp`.
///
/// Uses conditional `If-None-Match` (ETag) requests so fresh startups detect newly published
/// releases immediately without waiting 24 hours and without consuming GitHub's unauthenticated
/// API rate limit when nothing changed (`304 Not Modified`). A short 60-second burst guard avoids
/// duplicate requests when startup and `doctor` run back-to-back.
pub async fn check_for_update(force: bool) -> Result<UpdateCheckResult> {
    let now = now_ms();
    let current_ver = current_version();
    let cached = load_cached_check();
    if !force
        && let Some(c) = &cached
        && cache_is_within_burst_window(c, now, current_ver)
    {
        return Ok(c.clone());
    }

    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let client = github_api_client(HTTP_TIMEOUT)?;
    let mut req = client
        .get(&url)
        .header("Accept", "application/vnd.github+json");
    if !force
        && let Some(etag) = cached.as_ref().and_then(|c| c.etag.as_deref())
        && !etag.trim().is_empty()
    {
        req = req.header(reqwest::header::IF_NONE_MATCH, etag.trim());
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(err) => {
            if !force && let Some(c) = cached {
                let checked_at = c.checked_at_ms;
                return Ok(refresh_cached_for_current_version(c, checked_at, current_ver));
            }
            return Err(err).context("failed to query GitHub Releases");
        }
    };

    if resp.status() == reqwest::StatusCode::NOT_MODIFIED
        && let Some(c) = cached
    {
        let refreshed = refresh_cached_for_current_version(c, now, current_ver);
        save_cached_check(&refreshed);
        return Ok(refreshed);
    }

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        let res = UpdateCheckResult {
            current_version: current_ver.to_string(),
            latest_version: None,
            update_available: false,
            release_url: Some(format!("https://github.com/{GITHUB_REPO}/releases")),
            checked_at_ms: now,
            assets: vec![],
            etag: None,
            installed_version: None,
        };
        save_cached_check(&res);
        return Ok(res);
    }

    if !resp.status().is_success() {
        let status = resp.status();
        if !force && let Some(c) = cached {
            debug!("GitHub Releases API returned HTTP {status}; falling back to cached update info");
            let checked_at = c.checked_at_ms;
            return Ok(refresh_cached_for_current_version(c, checked_at, current_ver));
        }
        anyhow::bail!("GitHub Releases API returned HTTP {status}");
    }

    let etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let rel: GitHubRelease = resp
        .json()
        .await
        .context("failed to parse GitHub Release JSON")?;
    let latest_clean = rel.tag_name.trim().trim_start_matches(['v', 'V']).to_string();
    let update_available =
        compare_semver(&latest_clean, current_ver) == std::cmp::Ordering::Greater;

    let assets = rel
        .assets
        .into_iter()
        .map(|a| ReleaseAssetInfo {
            name: a.name,
            download_url: a.browser_download_url,
        })
        .collect();

    let prev_installed = cached.and_then(|c| c.installed_version).filter(|v| {
        v == &latest_clean && compare_semver(v, current_ver) == std::cmp::Ordering::Greater
    });

    let res = UpdateCheckResult {
        current_version: current_ver.to_string(),
        latest_version: Some(latest_clean),
        update_available,
        release_url: rel.html_url,
        checked_at_ms: now,
        assets,
        etag,
        installed_version: prev_installed,
    };
    save_cached_check(&res);
    Ok(res)
}

fn find_platform_release_asset(check: &UpdateCheckResult) -> Option<ReleaseAssetInfo> {
    platform_asset_name().and_then(|want| {
        check
            .assets
            .iter()
            .find(|a| a.name == want)
            .cloned()
    })
}

fn should_auto_install_in_background(
    auto_update: bool,
    in_git_checkout: bool,
    has_platform_asset: bool,
) -> bool {
    auto_update && !in_git_checkout && has_platform_asset
}

async fn apply_release_archive_from_check(
    check: &UpdateCheckResult,
    latest: &str,
    archive_asset: &ReleaseAssetInfo,
) -> Result<UpdateApplyResult> {
    let client = download_client(DOWNLOAD_TIMEOUT)?;

    // Fetch SHA256SUMS.txt if attached to the release and verify strictly.
    let checksums: Option<HashMap<String, String>> = if let Some(sum_asset) = check
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
    {
        let sum_url = validate_github_download_url(&sum_asset.download_url)?;
        let text = client
            .get(sum_url)
            .send()
            .await
            .context("failed to download SHA256SUMS.txt")?
            .error_for_status()?
            .text()
            .await?;
        Some(parse_sha256sums(&text))
    } else {
        None
    };

    let current_exe = resolve_live_executable_path()?;

    let archive_bytes = download_verified_asset(
        &client,
        archive_asset,
        checksums.as_ref(),
        &archive_asset.name,
    )
    .await?;

    // Extract and validate binary, package.json, and all plugin JS modules in memory BEFORE
    // touching disk so a corrupt archive or manifest mismatch never leaves binary and JS out of sync.
    let bundle = extract_release_bundle(&archive_asset.name, &archive_bytes)?;

    let installed_plugin_dir = detect_installed_plugin_dir(&current_exe);
    let mut pending_package_json: Option<(PathBuf, Bytes)> = None;
    if let Some(plugin_dir) = installed_plugin_dir.as_deref()
        && detect_git_repo_root().is_none()
        && let Some(install_root) = plugin_dir.parent()
    {
        let pkg_path = install_root.join("package.json");
        if pkg_path.is_file() {
            pending_package_json = Some((pkg_path, bundle.package_json.clone()));
        }
    }

    let plugin_update = installed_plugin_dir
        .as_deref()
        .map(|dir| (dir, bundle.plugin_files.as_slice()));
    let pkg_update = pending_package_json
        .as_ref()
        .map(|(path, bytes)| (path.as_path(), bytes.as_ref()));

    commit_staged_update(&current_exe, &bundle.binary, plugin_update, pkg_update)?;

    let mut updated_cache = check.clone();
    updated_cache.installed_version = Some(latest.to_string());
    save_cached_check(&updated_cache);

    Ok(UpdateApplyResult {
        updated: true,
        current_version: check.current_version.clone(),
        latest_version: Some(latest.to_string()),
        method: format!("release-archive ({})", archive_asset.name),
        restart_required: true,
        message: format!(
            "Updated agyrs-omp v{} -> v{} ({}). Restart OMP to load the new binary.",
            check.current_version, latest, archive_asset.name
        ),
    })
}

/// Check for a newer release on startup (without a 24h wait) and, when `auto_update` is enabled
/// on an installed binary (never inside a git source checkout), download, SHA-256 verify, and
/// atomically install it in the background — matching OMP's own background auto-updater.
pub async fn run_startup_auto_update(auto_update: bool) -> Option<BackgroundUpdateOutcome> {
    let _lock = UpdateFileLock::try_acquire()?;
    let check = match check_for_update(false).await {
        Ok(c) => c,
        Err(err) => {
            debug!("startup update check skipped/failed: {err:#}");
            return None;
        }
    };

    if !check.update_available {
        return None;
    }
    let latest = check.latest_version.clone()?;
    let current = check.current_version.clone();

    if check.installed_version.as_deref() == Some(latest.as_str()) {
        return Some(BackgroundUpdateOutcome::Updated {
            message: format!(
                "Updated agyrs-omp v{current} -> v{latest} in the background. Restart OMP to use the new version."
            ),
            current_version: current,
            latest_version: latest,
        });
    }

    let archive_asset = find_platform_release_asset(&check);
    let in_git_checkout = detect_git_repo_root().is_some();

    if should_auto_install_in_background(auto_update, in_git_checkout, archive_asset.is_some())
        && let Some(asset) = archive_asset
    {
        info!(
            current = %current,
            latest = %latest,
            asset = %asset.name,
            "auto-updating agyrs-omp in the background"
        );
        match apply_release_archive_from_check(&check, &latest, &asset).await {
            Ok(_) => {
                info!(
                    current = %current,
                    latest = %latest,
                    "background auto-update completed; restart OMP to load new version"
                );
                return Some(BackgroundUpdateOutcome::Updated {
                    message: format!(
                        "Updated agyrs-omp v{current} -> v{latest} in the background. Restart OMP to use the new version."
                    ),
                    current_version: current,
                    latest_version: latest,
                });
            }
            Err(err) => {
                warn!(
                    current = %current,
                    latest = %latest,
                    "background auto-update failed; falling back to update notification: {err:#}"
                );
            }
        }
    }

    Some(BackgroundUpdateOutcome::Available {
        message: format!(
            "agyrs-omp v{latest} available (current v{current}) — run /agyrs update"
        ),
        current_version: current,
        latest_version: latest,
    })
}

/// Apply an update from GitHub Releases (verifying SHA-256 checksums) or via git/cargo for
/// source checkouts if no prebuilt asset exists for this platform.
pub async fn perform_update(force: bool) -> Result<UpdateApplyResult> {
    let _lock = UpdateFileLock::try_acquire().context(
        "Another agyrs-omp update is already in progress. Wait a moment and try again.",
    )?;
    let check = check_for_update(true).await?;
    let Some(latest) = &check.latest_version else {
        // No GitHub release published yet — try git pull + cargo build if inside a git checkout.
        if let Some(repo_root) = detect_git_repo_root() {
            return update_from_git_checkout(&repo_root, None).await;
        }
        return Ok(UpdateApplyResult {
            updated: false,
            current_version: check.current_version,
            latest_version: None,
            method: "none".to_string(),
            restart_required: false,
            message: "No published GitHub release found yet.".to_string(),
        });
    };

    if !force && !check.update_available {
        return Ok(UpdateApplyResult {
            updated: false,
            current_version: check.current_version.clone(),
            latest_version: Some(latest.clone()),
            method: "none".to_string(),
            restart_required: false,
            message: format!("Already up to date (v{}).", check.current_version),
        });
    }

    if !force && check.installed_version.as_deref() == Some(latest.as_str()) {
        return Ok(UpdateApplyResult {
            updated: false,
            current_version: check.current_version.clone(),
            latest_version: Some(latest.clone()),
            method: "already-installed".to_string(),
            restart_required: true,
            message: format!(
                "agyrs-omp v{latest} is already installed (running v{}). Restart OMP to load the new version.",
                check.current_version
            ),
        });
    }

    // Prefer git pull + cargo build for source checkouts so `/agyrs update` never overwrites
    // tracked `plugin/*.js` files with a release archive and dirties the checkout.
    if let Some(repo_root) = detect_git_repo_root() {
        return update_from_git_checkout(&repo_root, Some(latest.clone())).await;
    }

    if let Some(archive_asset) = find_platform_release_asset(&check) {
        return apply_release_archive_from_check(&check, latest, &archive_asset).await;
    }

    anyhow::bail!(
        "Release v{latest} has no prebuilt binary for {}-{}. Update manually from {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        check
            .release_url
            .unwrap_or_else(|| format!("https://github.com/{GITHUB_REPO}/releases"))
    )
}

async fn download_verified_asset(
    client: &reqwest::Client,
    asset: &ReleaseAssetInfo,
    checksums: Option<&HashMap<String, String>>,
    label: &str,
) -> Result<Bytes> {
    let url = validate_github_download_url(&asset.download_url)?;
    let bytes = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to download {label}"))?
        .error_for_status()?
        .bytes()
        .await?;

    if let Some(sums) = checksums {
        let expected_hex = sums.get(&asset.name).with_context(|| {
            format!(
                "SHA256SUMS.txt is missing a checksum entry for {}",
                asset.name
            )
        })?;
        verify_sha256(&bytes, expected_hex, &asset.name)?;
    }

    Ok(bytes)
}

fn stage_plugin_directory(plugin_dir: &Path, files: &[(String, Bytes)]) -> Result<PathBuf> {
    let parent = plugin_dir
        .parent()
        .context("plugin directory has no parent directory")?;
    let stage_dir = parent.join(format!(
        ".plugin-stage-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&stage_dir).with_context(|| {
        format!(
            "failed to create staged plugin directory {}",
            stage_dir.display()
        )
    })?;

    let write_res: Result<()> = (|| {
        // Preserve any local test files (e.g., `index.test.js`) when updating a checkout layout,
        // while letting removed/renamed production `.js` modules disappear cleanly on swap.
        if let Ok(entries) = std::fs::read_dir(plugin_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.ends_with(".test.js") && entry.path().is_file() {
                    std::fs::copy(entry.path(), stage_dir.join(&name)).with_context(|| {
                        format!("failed to preserve test file {}", entry.path().display())
                    })?;
                }
            }
        }
        for (name, bytes) in files {
            let valid = validate_plugin_filename(name)?;
            std::fs::write(stage_dir.join(valid), bytes).with_context(|| {
                format!("failed to stage plugin/{valid} in {}", stage_dir.display())
            })?;
        }
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_dir_all(&stage_dir);
        return Err(err);
    }

    Ok(stage_dir)
}

fn rollback_plugin_swap(plugin_dir: &Path, backup_dir: &Path) {
    if backup_dir.exists() {
        let _ = remove_dir_all_resilient(plugin_dir);
        let _ = rename_with_retry(backup_dir, plugin_dir);
    }
}

/// Best-effort cleanup of stale side-by-side backup binaries (`<exe>.old` and `<exe>.old-*`)
/// left behind by previous Windows upgrades while another OMP session still held the old binary.
fn cleanup_stale_old_binaries(exe_parent: &Path, exe_name: &str) {
    let legacy_old = format!("{exe_name}.old");
    let unique_prefix = format!("{exe_name}.old-");
    let Ok(entries) = std::fs::read_dir(exe_parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == legacy_old || name_str.starts_with(&unique_prefix) {
            let path = entry.path();
            if path.is_file() {
                let _ = remove_file_resilient(&path);
            }
        }
    }
}

/// Commit the executable, `plugin/` directory, and optional `package.json` using sibling staging
/// and rollback on failure so binary and ESM plugin modules never end up half-updated, and
/// obsolete plugin modules are removed automatically.
fn commit_staged_update(
    current_exe: &Path,
    bin_bytes: &[u8],
    plugin_update: Option<(&Path, &[(String, Bytes)])>,
    package_json_update: Option<(&Path, &[u8])>,
) -> Result<()> {
    let exe_parent = current_exe
        .parent()
        .context("current executable has no parent directory")?;
    let token = uuid::Uuid::new_v4().simple().to_string();
    let exe_stage = exe_parent.join(format!(".agyrs-omp-update-{token}.tmp"));
    std::fs::write(&exe_stage, bin_bytes)
        .with_context(|| format!("failed to write update temp file {}", exe_stage.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) =
            std::fs::set_permissions(&exe_stage, std::fs::Permissions::from_mode(0o755))
        {
            let _ = std::fs::remove_file(&exe_stage);
            return Err(err).context("failed to set executable permissions on staged binary");
        }
    }

    let staged_plugin = match plugin_update {
        Some((plugin_dir, files)) if !files.is_empty() => {
            match stage_plugin_directory(plugin_dir, files) {
                Ok(stage_dir) => Some((plugin_dir, stage_dir)),
                Err(err) => {
                    let _ = std::fs::remove_file(&exe_stage);
                    return Err(err);
                }
            }
        }
        _ => None,
    };

    let original_pkg_bytes = match package_json_update {
        Some((pkg_path, _)) if pkg_path.is_file() => match std::fs::read(pkg_path) {
            Ok(bytes) => Some(bytes),
            Err(err) => {
                let _ = std::fs::remove_file(&exe_stage);
                if let Some((_, ref stage_dir)) = staged_plugin {
                    let _ = std::fs::remove_dir_all(stage_dir);
                }
                return Err(err).with_context(|| {
                    format!("failed to read existing {}", pkg_path.display())
                });
            }
        },
        _ => None,
    };

    // Step 1: Swap `plugin/` atomically via sibling backup so all ESM modules update together
    // and removed helper files do not linger as orphans.
    let mut plugin_backup: Option<(&Path, PathBuf)> = None;
    if let Some((plugin_dir, stage_dir)) = staged_plugin {
        let backup_dir = plugin_dir
            .parent()
            .context("plugin directory has no parent directory")?
            .join(format!(".plugin-backup-{token}"));
        let had_existing = plugin_dir.exists();
        if had_existing && let Err(err) = rename_with_retry(plugin_dir, &backup_dir) {
            let _ = remove_dir_all_resilient(&stage_dir);
            let _ = remove_file_resilient(&exe_stage);
            return Err(err).with_context(|| {
                format!(
                    "failed to move existing plugin dir {} aside",
                    plugin_dir.display()
                )
            });
        }
        if let Err(err) = rename_with_retry(&stage_dir, plugin_dir) {
            if had_existing {
                let _ = rename_with_retry(&backup_dir, plugin_dir);
            }
            let _ = remove_dir_all_resilient(&stage_dir);
            let _ = remove_file_resilient(&exe_stage);
            return Err(err).with_context(|| {
                format!("failed to move staged plugin dir into {}", plugin_dir.display())
            });
        }
        if had_existing {
            plugin_backup = Some((plugin_dir, backup_dir));
        }
    }

    // Step 2: Atomically replace `package.json` if requested.
    let mut pkg_committed: Option<&Path> = None;
    if let Some((pkg_path, pkg_bytes)) = package_json_update {
        if let Err(err) = write_file_atomic(pkg_path, pkg_bytes) {
            if let Some((plugin_dir, backup_dir)) = &plugin_backup {
                rollback_plugin_swap(plugin_dir, backup_dir);
            }
            let _ = remove_file_resilient(&exe_stage);
            return Err(err)
                .with_context(|| format!("failed to replace {}", pkg_path.display()));
        }
        pkg_committed = Some(pkg_path);
    }

    if let Some(exe_name) = current_exe.file_name().and_then(|n| n.to_str()) {
        cleanup_stale_old_binaries(exe_parent, exe_name);
    }

    // Step 3: Replace the executable, rolling back `package.json` and `plugin/` on any error.
    let exe_swap_res: Result<Option<PathBuf>> = (|| {
        #[cfg(windows)]
        {
            // Use a unique backup name per swap (matching install.ps1) so an earlier running
            // session holding an older `.exe.old-*` image lock never blocks a new update.
            let exe_name = current_exe
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("agyrs-omp.exe");
            let backup = exe_parent.join(format!("{exe_name}.old-{token}"));
            let had_exe = current_exe.exists();
            if had_exe {
                rename_with_retry(current_exe, &backup)
                    .context("failed to move running Windows executable aside")?;
            }
            if let Err(err) = rename_with_retry(&exe_stage, current_exe) {
                if had_exe {
                    let _ = rename_with_retry(&backup, current_exe);
                }
                let _ = remove_file_resilient(&exe_stage);
                return Err(err).context("failed to move new binary into place");
            }
            Ok(None)
        }

        #[cfg(not(windows))]
        {
            let backup = exe_parent.join(format!(".agyrs-omp-backup-{token}"));
            let had_exe = current_exe.exists();
            if had_exe {
                rename_with_retry(current_exe, &backup)
                    .with_context(|| format!("failed to back up {}", current_exe.display()))?;
            }
            if let Err(err) = rename_with_retry(&exe_stage, current_exe) {
                if had_exe {
                    let _ = rename_with_retry(&backup, current_exe);
                }
                let _ = remove_file_resilient(&exe_stage);
                return Err(err)
                    .with_context(|| format!("failed to replace {}", current_exe.display()));
            }
            Ok(had_exe.then_some(backup))
        }
    })();

    match exe_swap_res {
        Ok(exe_backup) => {
            if let Some((_, backup_dir)) = plugin_backup {
                let _ = remove_dir_all_resilient(&backup_dir);
            }
            if let Some(backup_file) = exe_backup {
                let _ = remove_file_resilient(&backup_file);
            }
            Ok(())
        }
        Err(err) => {
            if let Some(pkg_path) = pkg_committed {
                if let Some(orig) = original_pkg_bytes.as_deref() {
                    let _ = write_file_atomic(pkg_path, orig);
                } else {
                    let _ = remove_file_resilient(pkg_path);
                }
            }
            if let Some((plugin_dir, backup_dir)) = &plugin_backup {
                rollback_plugin_swap(plugin_dir, backup_dir);
            }
            let _ = remove_file_resilient(&exe_stage);
            Err(err)
        }
    }
}

pub fn validate_plugin_filename(name: &str) -> Result<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed != name
        || trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || !trimmed.ends_with(".js")
        || trimmed.ends_with(".test.js")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        anyhow::bail!("invalid plugin filename '{name}'");
    }
    Ok(trimmed)
}

/// Extract the plugin module list from `package.json`'s `"files"` field (`"plugin/<name>.js"`).
/// Returns `Ok(None)` if `package.json` has no `plugin/*.js` entries.
pub fn parse_package_json_plugin_files(raw: &str) -> Result<Option<Vec<String>>> {
    let pkg: PackageJsonManifest =
        serde_json::from_str(raw).context("failed to parse package.json")?;
    let mut out = Vec::new();
    for entry in pkg.files {
        let trimmed = entry.trim().trim_start_matches("./");
        if let Some(name) = trimmed.strip_prefix("plugin/")
            && name.ends_with(".js")
            && !name.ends_with(".test.js")
        {
            let valid = validate_plugin_filename(name)?;
            if !out.iter().any(|existing| existing == valid) {
                out.push(valid.to_string());
            }
        }
    }
    if out.is_empty() {
        return Ok(None);
    }
    if !out.iter().any(|f| f == "index.js") {
        anyhow::bail!("package.json plugin files list must include 'plugin/index.js'");
    }
    Ok(Some(out))
}

#[derive(Debug, PartialEq, Eq)]
enum BundleEntryKind {
    Binary,
    PackageJson,
    PluginFile(String),
}

fn normalize_safe_archive_path(raw: &str) -> Result<&str> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        anyhow::bail!("unsafe archive entry path '{raw}'");
    }
    let stripped = raw.strip_prefix("./").unwrap_or(raw);
    let trimmed = stripped.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok("");
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." || segment.contains(':') {
            anyhow::bail!("unsafe archive entry path '{raw}'");
        }
    }
    Ok(trimmed)
}

fn validate_archive_dir_path(raw: &str) -> Result<()> {
    let norm = normalize_safe_archive_path(raw)?;
    if matches!(norm, "" | "bin" | "plugin") {
        Ok(())
    } else {
        anyhow::bail!("unexpected directory '{raw}' in release archive")
    }
}

fn classify_bundle_entry_path(raw: &str, expected_bin_name: &str) -> Result<BundleEntryKind> {
    let norm = normalize_safe_archive_path(raw)?;
    if norm == format!("bin/{expected_bin_name}") {
        return Ok(BundleEntryKind::Binary);
    }
    if norm == "package.json" {
        return Ok(BundleEntryKind::PackageJson);
    }
    if let Some(name) = norm.strip_prefix("plugin/") {
        let valid = validate_plugin_filename(name)?;
        return Ok(BundleEntryKind::PluginFile(valid.to_string()));
    }
    anyhow::bail!("unexpected file '{raw}' in release archive")
}

fn read_bounded<R: Read>(reader: R, max_bytes: u64, label: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read {label} from release archive"))?;
    if buf.len() as u64 > max_bytes {
        anyhow::bail!("{label} exceeds maximum allowed size ({max_bytes} bytes)");
    }
    Ok(buf)
}

fn finalize_extracted_bundle(
    binary: Option<Vec<u8>>,
    package_json: Option<Vec<u8>>,
    mut plugin_files: Vec<(String, Bytes)>,
    expected_bin_name: &str,
) -> Result<ExtractedReleaseBundle> {
    let binary = binary.with_context(|| {
        format!("release archive is missing required binary 'bin/{expected_bin_name}'")
    })?;
    if binary.is_empty() {
        anyhow::bail!("release archive binary 'bin/{expected_bin_name}' is empty");
    }

    let pkg_bytes = package_json.context("release archive is missing required 'package.json'")?;
    let pkg_str = std::str::from_utf8(&pkg_bytes)
        .context("release archive 'package.json' is not valid UTF-8")?;
    let mut expected_files = parse_package_json_plugin_files(pkg_str)?
        .context("release archive 'package.json' lists no plugin/*.js modules")?;
    expected_files.sort();

    plugin_files.sort_by(|a, b| a.0.cmp(&b.0));
    let actual_files: Vec<String> = plugin_files.iter().map(|(name, _)| name.clone()).collect();
    if actual_files != expected_files {
        anyhow::bail!(
            "release archive plugin files mismatch package.json: archive={actual_files:?}, package.json={expected_files:?}"
        );
    }

    Ok(ExtractedReleaseBundle {
        binary,
        package_json: Bytes::from(pkg_bytes),
        plugin_files,
    })
}

pub fn extract_tar_gz_bundle(
    archive_bytes: &[u8],
    expected_bin_name: &str,
) -> Result<ExtractedReleaseBundle> {
    let gz = flate2::read::GzDecoder::new(Cursor::new(archive_bytes));
    let mut archive = tar::Archive::new(gz);
    let entries = archive
        .entries()
        .context("failed to read .tar.gz release archive")?;

    let mut binary: Option<Vec<u8>> = None;
    let mut package_json: Option<Vec<u8>> = None;
    let mut plugin_files: Vec<(String, Bytes)> = Vec::new();

    for entry_res in entries {
        let entry = entry_res.context("corrupt entry in .tar.gz release archive")?;
        let entry_type = entry.header().entry_type();
        let raw_path = entry
            .path()
            .context("invalid path in .tar.gz release archive")?
            .to_str()
            .context("non-UTF-8 path in .tar.gz release archive")?
            .to_string();

        if entry_type.is_dir() {
            validate_archive_dir_path(&raw_path)?;
            continue;
        }
        if !entry_type.is_file() {
            anyhow::bail!("refusing non-regular entry '{raw_path}' in release archive");
        }

        match classify_bundle_entry_path(&raw_path, expected_bin_name)? {
            BundleEntryKind::Binary => {
                if binary.is_some() {
                    anyhow::bail!("duplicate binary entry '{raw_path}' in release archive");
                }
                binary = Some(read_bounded(entry, MAX_BINARY_BYTES, &raw_path)?);
            }
            BundleEntryKind::PackageJson => {
                if package_json.is_some() {
                    anyhow::bail!("duplicate package.json entry in release archive");
                }
                package_json = Some(read_bounded(entry, MAX_PACKAGE_JSON_BYTES, &raw_path)?);
            }
            BundleEntryKind::PluginFile(name) => {
                if plugin_files.iter().any(|(existing, _)| existing == &name) {
                    anyhow::bail!("duplicate plugin/{name} entry in release archive");
                }
                let data = read_bounded(entry, MAX_PLUGIN_FILE_BYTES, &raw_path)?;
                plugin_files.push((name, Bytes::from(data)));
            }
        }
    }

    finalize_extracted_bundle(binary, package_json, plugin_files, expected_bin_name)
}

pub fn extract_zip_bundle(
    archive_bytes: &[u8],
    expected_bin_name: &str,
) -> Result<ExtractedReleaseBundle> {
    let mut archive = zip::ZipArchive::new(Cursor::new(archive_bytes))
        .context("failed to read .zip release archive")?;

    let mut binary: Option<Vec<u8>> = None;
    let mut package_json: Option<Vec<u8>> = None;
    let mut plugin_files: Vec<(String, Bytes)> = Vec::new();

    for i in 0..archive.len() {
        let file = archive
            .by_index(i)
            .with_context(|| format!("corrupt entry #{i} in .zip release archive"))?;
        let raw_path = file
            .name()
            .with_context(|| format!("invalid entry name #{i} in .zip release archive"))?
            .into_owned();

        if file.is_symlink() {
            anyhow::bail!("refusing symlink entry '{raw_path}' in release archive");
        }
        if file.is_dir() {
            validate_archive_dir_path(&raw_path)?;
            continue;
        }

        match classify_bundle_entry_path(&raw_path, expected_bin_name)? {
            BundleEntryKind::Binary => {
                if binary.is_some() {
                    anyhow::bail!("duplicate binary entry '{raw_path}' in release archive");
                }
                binary = Some(read_bounded(file, MAX_BINARY_BYTES, &raw_path)?);
            }
            BundleEntryKind::PackageJson => {
                if package_json.is_some() {
                    anyhow::bail!("duplicate package.json entry in release archive");
                }
                package_json = Some(read_bounded(file, MAX_PACKAGE_JSON_BYTES, &raw_path)?);
            }
            BundleEntryKind::PluginFile(name) => {
                if plugin_files.iter().any(|(existing, _)| existing == &name) {
                    anyhow::bail!("duplicate plugin/{name} entry in release archive");
                }
                let data = read_bounded(file, MAX_PLUGIN_FILE_BYTES, &raw_path)?;
                plugin_files.push((name, Bytes::from(data)));
            }
        }
    }

    finalize_extracted_bundle(binary, package_json, plugin_files, expected_bin_name)
}

pub fn extract_release_bundle(
    asset_name: &str,
    archive_bytes: &[u8],
) -> Result<ExtractedReleaseBundle> {
    if asset_name.ends_with(".tar.gz") {
        extract_tar_gz_bundle(archive_bytes, "agyrs-omp")
    } else if asset_name.ends_with(".zip") {
        extract_zip_bundle(archive_bytes, "agyrs-omp.exe")
    } else {
        anyhow::bail!("unsupported release archive format '{asset_name}'")
    }
}

fn detect_installed_plugin_dir(current_exe: &Path) -> Option<PathBuf> {
    // Case 1: standalone install `<install_dir>/bin/agyrs-omp` -> `<install_dir>/plugin`
    if let Some(bin_dir) = current_exe.parent()
        && let Some(install_dir) = bin_dir.parent()
    {
        let plugin_dir = install_dir.join("plugin");
        if plugin_dir.join("index.js").is_file() {
            return Some(plugin_dir);
        }
    }
    // Case 2: cargo checkout `<repo>/target/release/agyrs-omp` -> `<repo>/plugin`
    if let Some(repo_root) = current_exe
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
    {
        let plugin_dir = repo_root.join("plugin");
        if plugin_dir.join("index.js").is_file() {
            return Some(plugin_dir);
        }
    }
    None
}

fn detect_git_repo_root() -> Option<PathBuf> {
    let exe = resolve_live_executable_path().ok()?;
    let repo_root = exe.parent()?.parent()?.parent()?;
    if repo_root.join(".git").exists() && repo_root.join("Cargo.toml").is_file() {
        Some(repo_root.to_path_buf())
    } else {
        None
    }
}

async fn update_from_git_checkout(
    repo_root: &Path,
    latest_version: Option<String>,
) -> Result<UpdateApplyResult> {
    let status = tokio::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(repo_root)
        .output()
        .await
        .context("failed to run git status")?;
    if !status.stdout.is_empty() {
        anyhow::bail!(
            "Git checkout at {} has uncommitted changes; commit or stash them before running update.",
            repo_root.display()
        );
    }

    let pull = tokio::process::Command::new("git")
        .args(["pull", "--ff-only"])
        .current_dir(repo_root)
        .output()
        .await
        .context("failed to run git pull --ff-only")?;
    if !pull.status.success() {
        anyhow::bail!(
            "git pull failed: {}",
            String::from_utf8_lossy(&pull.stderr).trim()
        );
    }

    let build = tokio::process::Command::new("cargo")
        .args(["build", "--release"])
        .current_dir(repo_root)
        .output()
        .await
        .context("failed to run cargo build --release")?;
    if !build.status.success() {
        anyhow::bail!(
            "cargo build --release failed: {}",
            String::from_utf8_lossy(&build.stderr).trim()
        );
    }

    Ok(UpdateApplyResult {
        updated: true,
        current_version: current_version().to_string(),
        latest_version,
        method: "git-cargo-build".to_string(),
        restart_required: true,
        message: format!(
            "Pulled latest main and rebuilt release binary in {}. Restart OMP to load the new binary.",
            repo_root.display()
        ),
    })
}

pub fn parse_sha256sums(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        if let (Some(hash), Some(name)) = (parts.next(), parts.next()) {
            let clean_name = name.trim_start_matches('*');
            let clean_name = clean_name.strip_prefix("./").unwrap_or(clean_name);
            map.insert(clean_name.to_string(), hash.to_ascii_lowercase());
        }
    }
    map
}

pub fn verify_sha256(bytes: &[u8], expected_hex: &str, label: &str) -> Result<()> {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let actual_hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    if actual_hex != expected_hex.trim().to_ascii_lowercase() {
        anyhow::bail!(
            "SHA-256 mismatch for {label}: expected {}, got {actual_hex}",
            expected_hex.trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    #[test]
    fn semver_comparison_handles_v_prefix_and_prerelease() {
        assert_eq!(compare_semver("0.2.0", "0.1.0"), Ordering::Greater);
        assert_eq!(compare_semver("v0.1.0", "0.1.0"), Ordering::Equal);
        assert_eq!(compare_semver("0.1.0-beta.1", "0.1.0"), Ordering::Less);
        assert_eq!(compare_semver("0.2.0-beta.2", "0.2.0-beta.1"), Ordering::Greater);
        assert_eq!(compare_semver("0.2.0-beta.10", "0.2.0-beta.2"), Ordering::Greater);
        assert_eq!(compare_semver("0.2.0-rc.1", "0.2.0-beta.9"), Ordering::Greater);
        assert_eq!(compare_semver("0.2.0", "0.2.0-rc.1"), Ordering::Greater);
        assert_eq!(compare_semver("1.0.0", "0.9.9"), Ordering::Greater);
    }

    #[test]
    fn startup_check_uses_short_burst_window_and_recomputes_cached_304_state() {
        let now = 1_000_000_000;
        let cached = UpdateCheckResult {
            current_version: "0.2.0".to_string(),
            latest_version: Some("0.2.1".to_string()),
            update_available: true,
            release_url: Some("https://github.com/ve3dy/agyRS-omp/releases/tag/v0.2.1".to_string()),
            checked_at_ms: now - 10_000,
            assets: vec![],
            etag: Some("W/\"abc123\"".to_string()),
            installed_version: Some("0.2.1".to_string()),
        };

        // Within 60s burst window -> short-circuit allowed.
        assert!(cache_is_within_burst_window(&cached, now, "0.2.0"));
        // After 60s (no 24h wait!) -> must re-check with ETag immediately.
        assert!(!cache_is_within_burst_window(
            &cached,
            now + UPDATE_CHECK_MIN_INTERVAL_MS,
            "0.2.0"
        ));
        // After restarting into v0.2.1, 304 refresh clears stale update_available & installed_version.
        let refreshed = refresh_cached_for_current_version(cached, now + 90_000, "0.2.1");
        assert_eq!(refreshed.current_version, "0.2.1");
        assert!(!refreshed.update_available);
        assert_eq!(refreshed.installed_version, None);
        assert_eq!(refreshed.etag.as_deref(), Some("W/\"abc123\""));
    }

    #[test]
    fn background_auto_install_skips_git_checkouts_and_respects_config() {
        assert!(should_auto_install_in_background(true, false, true));
        assert!(!should_auto_install_in_background(false, false, true));
        assert!(!should_auto_install_in_background(true, true, true));
        assert!(!should_auto_install_in_background(true, false, false));
    }

    #[test]
    fn parse_sha256sums_and_verify_digest() {
        let data = b"agyrs-omp-test";
        let mut h = Sha256::new();
        h.update(data);
        let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();

        let sums = parse_sha256sums(&format!(
            "{hex}  *agyrs-omp-darwin-arm64\n{hex}  ./plugin-index.js\n{hex}  *./agyrs-omp-linux-x64\n"
        ));
        assert_eq!(sums.get("agyrs-omp-darwin-arm64").unwrap(), &hex);
        assert_eq!(sums.get("plugin-index.js").unwrap(), &hex);
        assert_eq!(sums.get("agyrs-omp-linux-x64").unwrap(), &hex);
        verify_sha256(data, &hex, "test-bin").unwrap();
        assert!(verify_sha256(data, "0000", "test-bin").is_err());
    }

    #[test]
    fn validate_github_download_url_enforces_https_and_host_allowlist() {
        assert!(
            validate_github_download_url(
                "https://github.com/ve3dy/agyRS-omp/releases/download/v0.1.1/SHA256SUMS.txt"
            )
            .is_ok()
        );
        assert!(
            validate_github_download_url(
                "https://objects.githubusercontent.com/github-production-release-asset-123/bin"
            )
            .is_ok()
        );
        assert!(
            validate_github_download_url("http://github.com/ve3dy/agyRS-omp/releases/bin").is_err()
        );
        assert!(validate_github_download_url("https://evil.example/bin").is_err());
        assert!(
            validate_github_download_url("https://user:pass@github.com/ve3dy/agyRS-omp/bin")
                .is_err()
        );
    }

    #[test]
    fn validate_plugin_filename_accepts_modules_and_rejects_traversal() {
        assert_eq!(validate_plugin_filename("index.js").unwrap(), "index.js");
        assert_eq!(validate_plugin_filename("stream.js").unwrap(), "stream.js");
        assert_eq!(
            validate_plugin_filename("my_mod-1.js").unwrap(),
            "my_mod-1.js"
        );
        assert!(validate_plugin_filename("").is_err());
        assert!(validate_plugin_filename("../index.js").is_err());
        assert!(validate_plugin_filename("sub/index.js").is_err());
        assert!(validate_plugin_filename("sub\\index.js").is_err());
        assert!(validate_plugin_filename(".hidden.js").is_err());
        assert!(validate_plugin_filename("index.test.js").is_err());
        assert!(validate_plugin_filename("package.json").is_err());
        assert!(validate_plugin_filename(" index.js ").is_err());
    }

    fn build_test_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut encoder =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            for (path, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, *path, Cursor::new(data))
                    .unwrap();
            }
            builder.finish().unwrap();
        }
        encoder.finish().unwrap()
    }

    fn build_test_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (path, data) in entries {
            writer.start_file(*path, opts).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn extract_tar_gz_bundle_unpacks_valid_archive_and_rejects_bad_entries() {
        let pkg = br#"{"name":"agyrs-omp","files":["plugin/index.js","plugin/stream.js"]}"#;
        let good = build_test_tar_gz(&[
            ("bin/agyrs-omp", b"elf-or-macho-binary"),
            ("package.json", pkg),
            ("plugin/index.js", b"export default {};"),
            ("plugin/stream.js", b"export const x = 1;"),
        ]);

        let bundle = extract_release_bundle("agyrs-omp-darwin-arm64.tar.gz", &good).unwrap();
        assert_eq!(bundle.binary, b"elf-or-macho-binary");
        assert_eq!(bundle.package_json.as_ref(), pkg);
        assert_eq!(bundle.plugin_files.len(), 2);
        assert_eq!(bundle.plugin_files[0].0, "index.js");
        assert_eq!(bundle.plugin_files[1].0, "stream.js");

        // Missing declared plugin file fails closed.
        let missing_js = build_test_tar_gz(&[
            ("bin/agyrs-omp", b"bin"),
            ("package.json", pkg),
            ("plugin/index.js", b"export default {};"),
        ]);
        assert!(extract_tar_gz_bundle(&missing_js, "agyrs-omp").is_err());

        // Unexpected extra file fails closed.
        let extra = build_test_tar_gz(&[
            ("bin/agyrs-omp", b"bin"),
            ("package.json", pkg),
            ("plugin/index.js", b"export default {};"),
            ("plugin/stream.js", b"export const x = 1;"),
            ("evil.sh", b"echo pwn"),
        ]);
        assert!(extract_tar_gz_bundle(&extra, "agyrs-omp").is_err());

        // Symlink entry fails closed.
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        {
            let mut builder = tar::Builder::new(&mut enc);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_cksum();
            builder
                .append_link(&mut header, "plugin/link.js", "/etc/passwd")
                .unwrap();
            builder.finish().unwrap();
        }
        let symlink_tar = enc.finish().unwrap();
        assert!(extract_tar_gz_bundle(&symlink_tar, "agyrs-omp").is_err());
    }

    #[test]
    fn extract_zip_bundle_unpacks_valid_archive_and_rejects_traversal() {
        let pkg = br#"{"name":"agyrs-omp","files":["plugin/index.js","plugin/bridge.js"]}"#;
        let good = build_test_zip(&[
            ("bin/agyrs-omp.exe", b"mz-pe-binary"),
            ("package.json", pkg),
            ("plugin/index.js", b"export default {};"),
            ("plugin/bridge.js", b"export const b = 1;"),
        ]);

        let bundle = extract_release_bundle("agyrs-omp-windows-x64.zip", &good).unwrap();
        assert_eq!(bundle.binary, b"mz-pe-binary");
        assert_eq!(bundle.package_json.as_ref(), pkg);
        assert_eq!(bundle.plugin_files.len(), 2);
        assert_eq!(bundle.plugin_files[0].0, "bridge.js");
        assert_eq!(bundle.plugin_files[1].0, "index.js");

        // Traversal entry fails closed.
        let traversal = build_test_zip(&[
            ("bin/agyrs-omp.exe", b"bin"),
            ("package.json", pkg),
            ("plugin/../evil.js", b"bad"),
        ]);
        assert!(extract_zip_bundle(&traversal, "agyrs-omp.exe").is_err());

        // Unsupported extension fails closed.
        assert!(extract_release_bundle("agyrs-omp-darwin-arm64", &good).is_err());
    }

    #[test]
    fn detect_installed_plugin_dir_finds_standalone_and_cargo_layouts() {
        let tmp = std::env::temp_dir().join(format!(
            "agyrs-updater-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let standalone_bin = tmp.join("standalone").join("bin").join("agyrs-omp");
        let standalone_plugin = tmp.join("standalone").join("plugin");
        std::fs::create_dir_all(standalone_bin.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&standalone_plugin).unwrap();
        std::fs::write(standalone_plugin.join("index.js"), "// ok").unwrap();
        assert_eq!(
            detect_installed_plugin_dir(&standalone_bin),
            Some(standalone_plugin)
        );

        let cargo_bin = tmp
            .join("repo")
            .join("target")
            .join("release")
            .join("agyrs-omp");
        let cargo_plugin = tmp.join("repo").join("plugin");
        std::fs::create_dir_all(cargo_bin.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&cargo_plugin).unwrap();
        std::fs::write(cargo_plugin.join("index.js"), "// ok").unwrap();
        assert_eq!(detect_installed_plugin_dir(&cargo_bin), Some(cargo_plugin));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_package_json_plugin_files_extracts_and_deduplicates() {
        let raw = r#"{
            "name": "agyrs-omp",
            "files": [
                "plugin/index.js",
                "./plugin/bridge.js",
                "plugin/index.js",
                "plugin/index.test.js",
                "README.md"
            ]
        }"#;
        let files = parse_package_json_plugin_files(raw).unwrap().unwrap();
        assert_eq!(files, vec!["index.js", "bridge.js"]);

        assert!(
            parse_package_json_plugin_files(r#"{"files":["README.md"]}"#)
                .unwrap()
                .is_none()
        );
        assert!(parse_package_json_plugin_files(r#"{"files":["plugin/bridge.js"]}"#).is_err());
        assert!(
            parse_package_json_plugin_files(r#"{"files":["plugin/index.js","plugin/../evil.js"]}"#)
                .is_err()
        );
    }

    #[test]
    fn commit_staged_update_swaps_atomically_and_removes_orphans() {
        let tmp = std::env::temp_dir().join(format!(
            "agyrs-commit-ok-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let bin_dir = tmp.join("bin");
        let plugin_dir = tmp.join("plugin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&plugin_dir).unwrap();

        let exe_path = bin_dir.join("agyrs-omp");
        let pkg_path = tmp.join("package.json");
        std::fs::write(&exe_path, b"old-bin").unwrap();
        std::fs::write(plugin_dir.join("index.js"), b"old-index").unwrap();
        std::fs::write(plugin_dir.join("stale_orphan.js"), b"should-be-removed").unwrap();
        std::fs::write(plugin_dir.join("index.test.js"), b"keep-test").unwrap();
        std::fs::write(&pkg_path, b"{\"version\":\"0.1.0\"}").unwrap();

        let new_files = vec![
            ("index.js".to_string(), Bytes::from_static(b"new-index")),
            ("bridge.js".to_string(), Bytes::from_static(b"new-bridge")),
        ];
        commit_staged_update(
            &exe_path,
            b"new-bin",
            Some((&plugin_dir, &new_files)),
            Some((&pkg_path, b"{\"version\":\"0.2.0\"}")),
        )
        .unwrap();

        assert_eq!(std::fs::read(&exe_path).unwrap(), b"new-bin");
        assert_eq!(std::fs::read(plugin_dir.join("index.js")).unwrap(), b"new-index");
        assert_eq!(std::fs::read(plugin_dir.join("bridge.js")).unwrap(), b"new-bridge");
        assert!(!plugin_dir.join("stale_orphan.js").exists());
        assert_eq!(
            std::fs::read(plugin_dir.join("index.test.js")).unwrap(),
            b"keep-test"
        );
        assert_eq!(
            std::fs::read(&pkg_path).unwrap(),
            b"{\"version\":\"0.2.0\"}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn commit_staged_update_rolls_back_plugin_and_pkg_when_exe_swap_fails() {
        let tmp = std::env::temp_dir().join(format!(
            "agyrs-commit-rb-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let bin_dir = tmp.join("bin");
        let plugin_dir = tmp.join("plugin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&plugin_dir).unwrap();

        // Make `current_exe` a non-empty directory inside a read-only / invalid target:
        // rename(dir -> backup) succeeds, then we pass a `pkg_path` whose target is an existing
        // directory so Step 2 (`write_file_atomic`) fails and triggers Step 1 rollback.
        let exe_path = bin_dir.join("agyrs-omp");
        let bad_pkg_dir = tmp.join("package.json");
        std::fs::write(&exe_path, b"old-bin").unwrap();
        std::fs::create_dir_all(&bad_pkg_dir).unwrap();
        std::fs::write(plugin_dir.join("index.js"), b"old-index").unwrap();
        std::fs::write(plugin_dir.join("legacy.js"), b"old-legacy").unwrap();

        let new_files = vec![("index.js".to_string(), Bytes::from_static(b"new-index"))];
        let res = commit_staged_update(
            &exe_path,
            b"new-bin",
            Some((&plugin_dir, &new_files)),
            Some((&bad_pkg_dir, b"{\"version\":\"0.2.0\"}")),
        );
        assert!(res.is_err());

        // Original binary and original plugin directory must both be intact.
        assert_eq!(std::fs::read(&exe_path).unwrap(), b"old-bin");
        assert_eq!(std::fs::read(plugin_dir.join("index.js")).unwrap(), b"old-index");
        assert_eq!(std::fs::read(plugin_dir.join("legacy.js")).unwrap(), b"old-legacy");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cleanup_stale_old_binaries_removes_legacy_and_tokenized_backups_only() {
        let tmp = std::env::temp_dir().join(format!(
            "agyrs-old-bin-cleanup-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let current = tmp.join("agyrs-omp.exe");
        let legacy = tmp.join("agyrs-omp.exe.old");
        let tokenized = tmp.join("agyrs-omp.exe.old-abc123");
        let unrelated = tmp.join("other-tool.exe.old");
        std::fs::write(&current, b"cur").unwrap();
        std::fs::write(&legacy, b"old1").unwrap();
        std::fs::write(&tokenized, b"old2").unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();

        cleanup_stale_old_binaries(&tmp, "agyrs-omp.exe");

        assert!(current.exists());
        assert!(!legacy.exists());
        assert!(!tokenized.exists());
        assert!(unrelated.exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
