use crate::config::{now_ms, update_check_path};
use crate::fs_util::{write_file_atomic, write_private_file_atomic};
use anyhow::{Context, Result};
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

        let bin_url = validate_github_download_url(&bin_asset.download_url)?;
        let bin_bytes = client
            .get(bin_url)
            .send()
            .await
            .with_context(|| format!("failed to download {}", bin_asset.name))?
            .error_for_status()?
            .bytes()
            .await?;

        if let Some(sums) = &checksums {
            let expected_hex = sums.get(&bin_asset.name).with_context(|| {
                format!(
                    "SHA256SUMS.txt is missing a checksum entry for {}",
                    bin_asset.name
                )
            })?;
            verify_sha256(&bin_bytes, expected_hex, &bin_asset.name)?;
        }

        // Download and verify all plugin JS modules BEFORE replacing the binary so a failed
        // download, invalid manifest, or checksum mismatch never leaves binary and JS out of sync.
        let mut pending_plugin_files: Vec<(String, PathBuf, Vec<u8>)> = Vec::new();
        let mut pending_package_json: Option<(PathBuf, Vec<u8>)> = None;

        if let Some(plugin_dir) = detect_installed_plugin_dir(&current_exe) {
            let manifest_files = if let Some(manifest_asset) = check
                .assets
                .iter()
                .find(|a| a.name == "plugin-manifest.json")
            {
                let manifest_url = validate_github_download_url(&manifest_asset.download_url)?;
                let manifest_bytes = client
                    .get(manifest_url)
                    .send()
                    .await
                    .context("failed to download plugin-manifest.json")?
                    .error_for_status()?
                    .bytes()
                    .await?;
                if let Some(sums) = &checksums {
                    let expected_hex = sums.get(&manifest_asset.name).with_context(|| {
                        format!(
                            "SHA256SUMS.txt is missing a checksum entry for {}",
                            manifest_asset.name
                        )
                    })?;
                    verify_sha256(&manifest_bytes, expected_hex, &manifest_asset.name)?;
                }
                let manifest_str = std::str::from_utf8(&manifest_bytes)
                    .context("plugin-manifest.json is not valid UTF-8")?;
                Some(parse_plugin_manifest(manifest_str)?)
            } else {
                None
            };

            let planned = plan_plugin_assets(&check.assets, manifest_files.as_deref())?;
            for (dest_name, asset) in planned {
                let asset_url = validate_github_download_url(&asset.download_url)?;
                let bytes = client
                    .get(asset_url)
                    .send()
                    .await
                    .with_context(|| format!("failed to download updated plugin/{dest_name}"))?
                    .error_for_status()?
                    .bytes()
                    .await?;
                if let Some(sums) = &checksums {
                    let expected_hex = sums.get(&asset.name).with_context(|| {
                        format!(
                            "SHA256SUMS.txt is missing a checksum entry for {}",
                            asset.name
                        )
                    })?;
                    verify_sha256(&bytes, expected_hex, &asset.name)?;
                }
                let dest_path = plugin_dir.join(&dest_name);
                pending_plugin_files.push((dest_name, dest_path, bytes.to_vec()));
            }

            // Keep standalone install's package.json in sync when shipped in the release.
            if detect_git_repo_root().is_none()
                && let Some(pkg_asset) = check.assets.iter().find(|a| a.name == "package.json")
                && let Some(install_root) = plugin_dir.parent()
            {
                let pkg_path = install_root.join("package.json");
                if pkg_path.is_file() {
                    let pkg_url = validate_github_download_url(&pkg_asset.download_url)?;
                    let pkg_bytes = client
                        .get(pkg_url)
                        .send()
                        .await
                        .context("failed to download updated package.json")?
                        .error_for_status()?
                        .bytes()
                        .await?;
                    if let Some(sums) = &checksums {
                        let expected_hex = sums.get(&pkg_asset.name).with_context(|| {
                            format!(
                                "SHA256SUMS.txt is missing a checksum entry for {}",
                                pkg_asset.name
                            )
                        })?;
                        verify_sha256(&pkg_bytes, expected_hex, &pkg_asset.name)?;
                    }
                    pending_package_json = Some((pkg_path, pkg_bytes.to_vec()));
                }
            }
        }

        // Write helper modules before `index.js` so relative ESM imports resolve even if interrupted.
        pending_plugin_files.sort_by_key(|(name, _, _)| (name == "index.js", name.clone()));

        replace_executable_atomic(&current_exe, &bin_bytes)?;
        for (_, dest_path, bytes) in pending_plugin_files {
            write_file_atomic(&dest_path, &bytes)?;
        }
        if let Some((pkg_path, pkg_bytes)) = pending_package_json {
            write_file_atomic(&pkg_path, &pkg_bytes)?;
        }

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

fn replace_executable_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest
        .parent()
        .context("current executable has no parent directory")?;
    let tmp_path = parent.join(format!(".agyrs-omp-update-{}.tmp", uuid::Uuid::new_v4().simple()));
    std::fs::write(&tmp_path, bytes)
        .with_context(|| format!("failed to write update temp file {}", tmp_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o755))?;
    }

    #[cfg(windows)]
    {
        let backup = dest.with_extension("exe.old");
        let _ = std::fs::remove_file(&backup);
        if dest.exists() {
            std::fs::rename(dest, &backup)
                .context("failed to move running Windows executable aside")?;
        }
        if let Err(err) = std::fs::rename(&tmp_path, dest) {
            let _ = std::fs::rename(&backup, dest);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err).context("failed to move new binary into place");
        }
    }

    #[cfg(not(windows))]
    {
        if let Err(err) = std::fs::rename(&tmp_path, dest) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err).with_context(|| format!("failed to replace {}", dest.display()));
        }
    }

    Ok(())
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
}
