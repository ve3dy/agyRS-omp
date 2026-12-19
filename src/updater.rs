use crate::config::{now_ms, update_check_path};
use crate::fs_util::{write_file_atomic, write_private_file_atomic};
use anyhow::{Context, Result};
use axum::body::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const GITHUB_REPO: &str = "ve3dy/agyRS-omp";
const UPDATE_CHECK_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);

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
struct PluginManifest {
    #[serde(default)]
    files: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct PackageJsonManifest {
    #[serde(default)]
    files: Vec<String>,
}

pub fn platform_asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("agyrs-omp-darwin-arm64"),
        ("macos", "x86_64") => Some("agyrs-omp-darwin-x64"),
        ("linux", "x86_64") => Some("agyrs-omp-linux-x64"),
        ("linux", "aarch64") => Some("agyrs-omp-linux-arm64"),
        ("windows", "x86_64") => Some("agyrs-omp-windows-x64.exe"),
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

/// Check GitHub Releases for a newer version of `agyrs-omp`.
/// When `force` is false, caches results for 24 hours in `update-check.json`.
pub async fn check_for_update(force: bool) -> Result<UpdateCheckResult> {
    let now = now_ms();
    if !force
        && let Some(cached) = load_cached_check()
        && cached.current_version == current_version()
        && now.saturating_sub(cached.checked_at_ms) < UPDATE_CHECK_TTL_MS
    {
        return Ok(cached);
    }

    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let client = github_api_client(HTTP_TIMEOUT)?;
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("failed to query GitHub Releases")?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        let res = UpdateCheckResult {
            current_version: current_version().to_string(),
            latest_version: None,
            update_available: false,
            release_url: Some(format!("https://github.com/{GITHUB_REPO}/releases")),
            checked_at_ms: now,
            assets: vec![],
        };
        save_cached_check(&res);
        return Ok(res);
    }

    if !resp.status().is_success() {
        anyhow::bail!("GitHub Releases API returned HTTP {}", resp.status());
    }

    let rel: GitHubRelease = resp
        .json()
        .await
        .context("failed to parse GitHub Release JSON")?;
    let latest_clean = rel.tag_name.trim().trim_start_matches(['v', 'V']).to_string();
    let update_available =
        compare_semver(&latest_clean, current_version()) == std::cmp::Ordering::Greater;

    let assets = rel
        .assets
        .into_iter()
        .map(|a| ReleaseAssetInfo {
            name: a.name,
            download_url: a.browser_download_url,
        })
        .collect();

    let res = UpdateCheckResult {
        current_version: current_version().to_string(),
        latest_version: Some(latest_clean),
        update_available,
        release_url: rel.html_url,
        checked_at_ms: now,
        assets,
    };
    save_cached_check(&res);
    Ok(res)
}

/// Apply an update from GitHub Releases (verifying SHA-256 checksums) or via git/cargo for
/// source checkouts if no prebuilt asset exists for this platform.
pub async fn perform_update(force: bool) -> Result<UpdateApplyResult> {
    let check = check_for_update(true).await?;
    let Some(ref latest) = check.latest_version else {
        // No GitHub release published yet — try git pull + cargo build if inside a git checkout.
        if let Some(repo_root) = detect_git_repo_root() {
            return update_from_git_checkout(&repo_root).await;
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

    let target_asset = platform_asset_name().and_then(|want| {
        check
            .assets
            .iter()
            .find(|a| a.name == want)
            .cloned()
    });

    if let Some(bin_asset) = target_asset {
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

        let current_exe =
            std::env::current_exe().context("failed to resolve current agyrs-omp binary path")?;

        let bin_bytes =
            download_verified_asset(&client, &bin_asset, checksums.as_ref(), &bin_asset.name)
                .await?;

        // Download and verify all plugin JS modules and package.json BEFORE committing anything
        // to disk so a failed download, invalid manifest, or checksum mismatch never leaves
        // binary and JS out of sync.
        let mut pending_plugin_files: Vec<(String, Bytes)> = Vec::new();
        let mut pending_package_json: Option<(PathBuf, Bytes)> = None;
        let installed_plugin_dir = detect_installed_plugin_dir(&current_exe);

        if let Some(plugin_dir) = installed_plugin_dir.as_deref() {
            let pkg_asset_bytes = if let Some(pkg_asset) =
                check.assets.iter().find(|a| a.name == "package.json")
            {
                let bytes = download_verified_asset(
                    &client,
                    pkg_asset,
                    checksums.as_ref(),
                    "updated package.json",
                )
                .await?;
                if detect_git_repo_root().is_none()
                    && let Some(install_root) = plugin_dir.parent()
                {
                    let pkg_path = install_root.join("package.json");
                    if pkg_path.is_file() {
                        pending_package_json = Some((pkg_path, bytes.clone()));
                    }
                }
                Some(bytes)
            } else {
                None
            };

            let manifest_files = if let Some(manifest_asset) = check
                .assets
                .iter()
                .find(|a| a.name == "plugin-manifest.json")
            {
                let manifest_bytes = download_verified_asset(
                    &client,
                    manifest_asset,
                    checksums.as_ref(),
                    "plugin-manifest.json",
                )
                .await?;
                let manifest_str = std::str::from_utf8(&manifest_bytes)
                    .context("plugin-manifest.json is not valid UTF-8")?;
                Some(parse_plugin_manifest(manifest_str)?)
            } else if let Some(pkg_bytes) = pkg_asset_bytes.as_deref() {
                let pkg_str = std::str::from_utf8(pkg_bytes)
                    .context("package.json is not valid UTF-8")?;
                parse_package_json_plugin_files(pkg_str)?
            } else {
                None
            };

            let planned = plan_plugin_assets(&check.assets, manifest_files.as_deref())?;
            for (dest_name, asset) in planned {
                let bytes = download_verified_asset(
                    &client,
                    &asset,
                    checksums.as_ref(),
                    &format!("updated plugin/{dest_name}"),
                )
                .await?;
                pending_plugin_files.push((dest_name, bytes));
            }
        }

        let plugin_update = installed_plugin_dir
            .as_deref()
            .filter(|_| !pending_plugin_files.is_empty())
            .map(|dir| (dir, pending_plugin_files.as_slice()));
        let pkg_update = pending_package_json
            .as_ref()
            .map(|(path, bytes)| (path.as_path(), bytes.as_ref()));

        commit_staged_update(&current_exe, &bin_bytes, plugin_update, pkg_update)?;

        return Ok(UpdateApplyResult {
            updated: true,
            current_version: check.current_version.clone(),
            latest_version: Some(latest.clone()),
            method: format!("release-binary ({})", bin_asset.name),
            restart_required: true,
            message: format!(
                "Updated agyrs-omp v{} -> v{} ({}). Restart OMP to load the new binary.",
                check.current_version, latest, bin_asset.name
            ),
        });
    }

    if let Some(repo_root) = detect_git_repo_root() {
        return update_from_git_checkout(&repo_root).await;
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
        let _ = std::fs::remove_dir_all(plugin_dir);
        let _ = std::fs::rename(backup_dir, plugin_dir);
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
        if had_existing && let Err(err) = std::fs::rename(plugin_dir, &backup_dir) {
            let _ = std::fs::remove_dir_all(&stage_dir);
            let _ = std::fs::remove_file(&exe_stage);
            return Err(err).with_context(|| {
                format!(
                    "failed to move existing plugin dir {} aside",
                    plugin_dir.display()
                )
            });
        }
        if let Err(err) = std::fs::rename(&stage_dir, plugin_dir) {
            if had_existing {
                let _ = std::fs::rename(&backup_dir, plugin_dir);
            }
            let _ = std::fs::remove_dir_all(&stage_dir);
            let _ = std::fs::remove_file(&exe_stage);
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
            if let Some((plugin_dir, ref backup_dir)) = plugin_backup {
                rollback_plugin_swap(plugin_dir, backup_dir);
            }
            let _ = std::fs::remove_file(&exe_stage);
            return Err(err)
                .with_context(|| format!("failed to replace {}", pkg_path.display()));
        }
        pkg_committed = Some(pkg_path);
    }

    // Step 3: Replace the executable, rolling back `package.json` and `plugin/` on any error.
    let exe_swap_res: Result<Option<PathBuf>> = (|| {
        #[cfg(windows)]
        {
            let backup = current_exe.with_extension("exe.old");
            let _ = std::fs::remove_file(&backup);
            let had_exe = current_exe.exists();
            if had_exe {
                std::fs::rename(current_exe, &backup)
                    .context("failed to move running Windows executable aside")?;
            }
            if let Err(err) = std::fs::rename(&exe_stage, current_exe) {
                if had_exe {
                    let _ = std::fs::rename(&backup, current_exe);
                }
                let _ = std::fs::remove_file(&exe_stage);
                return Err(err).context("failed to move new binary into place");
            }
            Ok(None)
        }

        #[cfg(not(windows))]
        {
            let backup = exe_parent.join(format!(".agyrs-omp-backup-{token}"));
            let had_exe = current_exe.exists();
            if had_exe {
                std::fs::rename(current_exe, &backup)
                    .with_context(|| format!("failed to back up {}", current_exe.display()))?;
            }
            if let Err(err) = std::fs::rename(&exe_stage, current_exe) {
                if had_exe {
                    let _ = std::fs::rename(&backup, current_exe);
                }
                let _ = std::fs::remove_file(&exe_stage);
                return Err(err)
                    .with_context(|| format!("failed to replace {}", current_exe.display()));
            }
            Ok(had_exe.then_some(backup))
        }
    })();

    match exe_swap_res {
        Ok(exe_backup) => {
            if let Some((_, backup_dir)) = plugin_backup {
                let _ = std::fs::remove_dir_all(&backup_dir);
            }
            if let Some(backup_file) = exe_backup {
                let _ = std::fs::remove_file(&backup_file);
            }
            Ok(())
        }
        Err(err) => {
            if let Some(pkg_path) = pkg_committed {
                if let Some(orig) = original_pkg_bytes.as_deref() {
                    let _ = write_file_atomic(pkg_path, orig);
                } else {
                    let _ = std::fs::remove_file(pkg_path);
                }
            }
            if let Some((plugin_dir, ref backup_dir)) = plugin_backup {
                rollback_plugin_swap(plugin_dir, backup_dir);
            }
            let _ = std::fs::remove_file(&exe_stage);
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

pub fn parse_plugin_manifest(raw: &str) -> Result<Vec<String>> {
    let manifest: PluginManifest =
        serde_json::from_str(raw).context("failed to parse plugin-manifest.json")?;
    let mut out = Vec::new();
    for file in manifest.files {
        let valid = validate_plugin_filename(&file)?;
        if !out.iter().any(|existing| existing == valid) {
            out.push(valid.to_string());
        }
    }
    if !out.iter().any(|f| f == "index.js") {
        anyhow::bail!("plugin-manifest.json must include 'index.js'");
    }
    Ok(out)
}

/// Extract the plugin module list from `package.json`'s `"files"` field (`"plugin/<name>.js"`).
/// Returns `Ok(None)` if `package.json` has no `plugin/*.js` entries (legacy format).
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

pub fn plan_plugin_assets(
    assets: &[ReleaseAssetInfo],
    manifest_files: Option<&[String]>,
) -> Result<Vec<(String, ReleaseAssetInfo)>> {
    let mut planned = Vec::new();
    if let Some(files) = manifest_files {
        for file in files {
            let valid = validate_plugin_filename(file)?;
            let want_asset = format!("plugin-{valid}");
            let asset = assets
                .iter()
                .find(|a| a.name == want_asset)
                .cloned()
                .with_context(|| {
                    format!(
                        "release is missing plugin asset '{want_asset}' listed in plugin-manifest.json"
                    )
                })?;
            planned.push((valid.to_string(), asset));
        }
        return Ok(planned);
    }

    // Legacy / manifest-less fallback: collect any `plugin-*.js` assets, or bare `index.js`.
    for asset in assets {
        if let Some(suffix) = asset.name.strip_prefix("plugin-")
            && let Ok(valid) = validate_plugin_filename(suffix)
            && !planned.iter().any(|(name, _)| name == valid)
        {
            planned.push((valid.to_string(), asset.clone()));
        }
    }
    if planned.is_empty()
        && let Some(index_asset) = assets.iter().find(|a| a.name == "index.js")
    {
        planned.push(("index.js".to_string(), index_asset.clone()));
    }
    Ok(planned)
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
    let exe = std::env::current_exe().ok()?;
    let repo_root = exe.parent()?.parent()?.parent()?;
    if repo_root.join(".git").exists() && repo_root.join("Cargo.toml").is_file() {
        Some(repo_root.to_path_buf())
    } else {
        None
    }
}

async fn update_from_git_checkout(repo_root: &Path) -> Result<UpdateApplyResult> {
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
        latest_version: None,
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

    #[test]
    fn parse_plugin_manifest_validates_files_and_requires_index() {
        let files = parse_plugin_manifest(
            r#"{"files":["index.js","bridge.js","stream.js","index.js"]}"#,
        )
        .unwrap();
        assert_eq!(files, vec!["index.js", "bridge.js", "stream.js"]);

        assert!(parse_plugin_manifest(r#"{"files":["bridge.js"]}"#).is_err());
        assert!(parse_plugin_manifest(r#"{"files":["index.js","../evil.js"]}"#).is_err());
        assert!(parse_plugin_manifest(r#"{"files":[]}"#).is_err());
    }

    #[test]
    fn plan_plugin_assets_uses_manifest_and_falls_back_to_legacy() {
        let assets = vec![
            ReleaseAssetInfo {
                name: "plugin-index.js".to_string(),
                download_url: "https://github.com/ve3dy/agyRS-omp/releases/download/v0.2.0/plugin-index.js".to_string(),
            },
            ReleaseAssetInfo {
                name: "plugin-stream.js".to_string(),
                download_url: "https://github.com/ve3dy/agyRS-omp/releases/download/v0.2.0/plugin-stream.js".to_string(),
            },
            ReleaseAssetInfo {
                name: "agyrs-omp-darwin-arm64".to_string(),
                download_url: "https://github.com/ve3dy/agyRS-omp/releases/download/v0.2.0/agyrs-omp-darwin-arm64".to_string(),
            },
        ];

        let manifest = vec!["index.js".to_string(), "stream.js".to_string()];
        let planned = plan_plugin_assets(&assets, Some(&manifest)).unwrap();
        assert_eq!(planned.len(), 2);
        assert_eq!(planned[0].0, "index.js");
        assert_eq!(planned[1].0, "stream.js");

        let missing = vec!["index.js".to_string(), "activity.js".to_string()];
        assert!(plan_plugin_assets(&assets, Some(&missing)).is_err());

        let legacy = plan_plugin_assets(&assets, None).unwrap();
        assert_eq!(legacy.len(), 2);

        let bare = vec![ReleaseAssetInfo {
            name: "index.js".to_string(),
            download_url: "https://github.com/ve3dy/agyRS-omp/releases/download/v0.1.0/index.js".to_string(),
        }];
        let bare_planned = plan_plugin_assets(&bare, None).unwrap();
        assert_eq!(bare_planned.len(), 1);
        assert_eq!(bare_planned[0].0, "index.js");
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
}
