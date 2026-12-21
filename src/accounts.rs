use crate::config::{PluginConfig, state_dir};
use crate::fs_util::{WINDOWS_RESERVED_NAMES, create_private_dir_all, remove_dir_all_resilient};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;

pub const DEFAULT_ACCOUNT_ID: &str = "default";
pub const DEFAULT_FAILOVER_COOLDOWN_SECS: u64 = 300;
const AUTH_FAILURE_COOLDOWN_SECS: u64 = 600;
const TRANSIENT_OVERLOAD_COOLDOWN_SECS: u64 = 60;
const MIN_COOLDOWN_SECS: u64 = 15;
const MAX_COOLDOWN_SECS: u64 = 3600;
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const OAUTH_LOGIN_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AccountProfile {
    pub id: String,
    /// When false (`default`), inherits the user's real OS HOME & keychain.
    /// When true, isolates HOME / XDG dirs under `state_dir()/accounts/<id>/home` so `agy`
    /// stores separate per-account credentials via its file token store without touching the OS keychain.
    pub isolated_home: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_name: Option<String>,
    #[serde(default)]
    pub disabled: bool,
}

impl Default for AccountProfile {
    fn default() -> Self {
        Self::default_system()
    }
}

impl AccountProfile {
    pub fn default_system() -> Self {
        Self {
            id: DEFAULT_ACCOUNT_ID.to_string(),
            isolated_home: false,
            email: None,
            tier_name: None,
            disabled: false,
        }
    }

    pub fn new_isolated(id: impl Into<String>) -> Result<Self> {
        let normalized = validate_account_id(&id.into())?;
        Ok(Self {
            id: normalized,
            isolated_home: true,
            email: None,
            tier_name: None,
            disabled: false,
        })
    }
}

/// Validate and normalize an account profile ID (`[a-z0-9][a-z0-9._-]{0,31}`, no `..`, trailing `.`,
/// or Windows reserved device names).
pub fn validate_account_id(raw: &str) -> Result<String> {
    let id = raw.trim().to_ascii_lowercase();
    if id.is_empty() {
        bail!("Account name cannot be empty");
    }
    if id.len() > 32 {
        bail!("Account name '{id}' is too long (maximum 32 characters)");
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        bail!("Account name '{id}' must start with a letter or digit");
    }
    if id.ends_with('.') || id.contains("..") {
        bail!("Invalid account name '{id}': cannot contain '..' or end with '.'");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'-' | b'_' | b'.'))
    {
        bail!(
            "Invalid account name '{id}': only lowercase letters, digits, '.', '-' and '_' are allowed"
        );
    }
    let stem = id.split('.').next().unwrap_or(&id);
    if WINDOWS_RESERVED_NAMES.contains(&stem) {
        bail!("Invalid account name '{id}': reserved device name");
    }
    Ok(id)
}

/// Derive a clean, unique account ID from a signed-in email address (e.g. `example@gmail.com` -> `example`,
/// `example.dev@gmail.com` -> `example.dev`), falling back to `account-2`, `account-3`, … if no email is present.
pub fn derive_account_id_from_email(
    email: Option<&str>,
    existing_ids: &HashSet<String>,
) -> String {
    let sanitize_slug = |raw: &str, max_len: usize| -> String {
        let mut out = String::new();
        let mut prev_sep = false;
        for ch in raw.trim().to_ascii_lowercase().chars() {
            if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
                out.push(ch);
                prev_sep = false;
            } else if matches!(ch, '.' | '-' | '_') {
                if out.is_empty() || (ch == '.' && prev_sep) {
                    continue;
                }
                if ch == '.' && out.ends_with('.') {
                    continue;
                }
                out.push(ch);
                prev_sep = ch == '.';
            } else if !out.is_empty() && !out.ends_with('-') && !out.ends_with('.') {
                out.push('-');
                prev_sep = false;
            }
        }
        let trimmed = out.trim_matches(['.', '-', '_']);
        let mut s: String = trimmed.chars().take(max_len).collect();
        while s.ends_with('.') || s.ends_with('-') || s.ends_with('_') {
            s.pop();
        }
        while s.contains("..") {
            s = s.replace("..", ".");
        }
        s
    };

    let (local_slug, domain_slug) = match email.and_then(|e| e.trim().split_once('@')) {
        Some((local, domain)) => {
            let l = sanitize_slug(local, 32);
            let dom_head = domain.split('.').next().unwrap_or("");
            let d = sanitize_slug(dom_head, 12);
            let d_opt = if d.is_empty() || matches!(d.as_str(), "gmail" | "googlemail") {
                None
            } else {
                Some(d)
            };
            (l, d_opt)
        }
        None => (String::new(), None),
    };

    if !local_slug.is_empty() && validate_account_id(&local_slug).is_ok() {
        if !existing_ids.contains(&local_slug) {
            return local_slug;
        }
        if let Some(dom) = domain_slug {
            let max_local = 32usize.saturating_sub(dom.len() + 1);
            let prefix = local_slug[..local_slug.len().min(max_local)]
                .trim_end_matches(['.', '-', '_']);
            if !prefix.is_empty() {
                let with_dom = format!("{prefix}-{dom}");
                if validate_account_id(&with_dom).is_ok() && !existing_ids.contains(&with_dom) {
                    return with_dom;
                }
            }
        }
        for n in 2..=999 {
            let suffix = format!("-{n}");
            let max_base = 32usize.saturating_sub(suffix.len());
            let base = local_slug[..local_slug.len().min(max_base)]
                .trim_end_matches(['.', '-', '_']);
            if base.is_empty() {
                break;
            }
            let candidate = format!("{base}{suffix}");
            if validate_account_id(&candidate).is_ok() && !existing_ids.contains(&candidate) {
                return candidate;
            }
        }
    }

    for n in 2..=9999 {
        let candidate = format!("account-{n}");
        if !existing_ids.contains(&candidate) {
            return candidate;
        }
    }
    format!("account-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
}

pub fn accounts_root_dir() -> PathBuf {
    state_dir().join("accounts")
}

pub fn account_root_dir(account_id: &str) -> PathBuf {
    accounts_root_dir().join(account_id)
}

pub fn account_home_dir(account_id: &str) -> PathBuf {
    account_root_dir(account_id).join("home")
}

/// Create an arbitrary isolated home directory with private permissions (`0700` on Unix).
pub fn ensure_home_dir(home: &Path) -> Result<()> {
    create_private_dir_all(home)
        .with_context(|| format!("failed to create account home dir {}", home.display()))
}

/// Remove orphaned `.pending-*` staging directories left behind by interrupted OAuth logins
/// that are older than the maximum OAuth login timeout plus a safety grace window.
pub fn sweep_stale_pending_account_dirs() {
    let root = accounts_root_dir();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    let stale_after = OAUTH_LOGIN_TIMEOUT + Duration::from_secs(60);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(".pending-") {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.is_dir()
            && let Ok(modified) = meta.modified()
            && modified.elapsed().unwrap_or_default() >= stale_after
        {
            let _ = remove_dir_all_resilient(&path);
        }
    }
}

/// Create the isolated home directory for an account with private permissions (`0700` on Unix).
pub fn ensure_account_home_dir(account_id: &str) -> Result<PathBuf> {
    let home = account_home_dir(account_id);
    ensure_home_dir(&home)?;
    Ok(home)
}

/// Environment variable overrides pointing `agy` at an isolated `home` directory using file token storage.
pub fn env_overrides_for_isolated_home(home: &Path) -> Result<Vec<(String, String)>> {
    ensure_home_dir(home)?;
    let home_str = home.display().to_string();
    let mut env = vec![
        ("HOME".to_string(), home_str.clone()),
        (
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(),
            "1".to_string(),
        ),
    ];

    #[cfg(unix)]
    {
        let cfg_dir = home.join(".config");
        let data_dir = home.join(".local").join("share");
        let cache_dir = home.join(".cache");
        create_private_dir_all(&cfg_dir)?;
        create_private_dir_all(&data_dir)?;
        create_private_dir_all(&cache_dir)?;
        env.push(("XDG_CONFIG_HOME".to_string(), cfg_dir.display().to_string()));
        env.push(("XDG_DATA_HOME".to_string(), data_dir.display().to_string()));
        env.push(("XDG_CACHE_HOME".to_string(), cache_dir.display().to_string()));
    }

    #[cfg(target_os = "linux")]
    {
        let run_dir = home.join(".run");
        create_private_dir_all(&run_dir)?;
        env.push(("XDG_RUNTIME_DIR".to_string(), run_dir.display().to_string()));
        // Belt-and-suspenders alongside AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 so Secret Service
        // is never contacted even on older `agy` builds.
        env.push((
            "DBUS_SESSION_BUS_ADDRESS".to_string(),
            format!("unix:path={}/no-dbus", run_dir.display()),
        ));
    }

    #[cfg(windows)]
    {
        // Only override `USERPROFILE` (used by `agy` to resolve `<home>\.gemini\<app_data_dir>`).
        // Do NOT override `APPDATA` or `LOCALAPPDATA`: browsers spawned by `agy login` (Chrome,
        // Edge, Brave, Firefox) read `LOCALAPPDATA`/`APPDATA` for their user profile directory,
        // so redirecting them causes a blank browser profile to be created inside `.pending-*`
        // and leaves open handles that break directory promotion with `Access is denied (os error 5)`.
        env.push(("USERPROFILE".to_string(), home_str));
    }

    Ok(env)
}

/// Environment variable overrides to isolate `agy` credentials for `account`.
///
/// - For `isolated_home == false` (`default`): returns an empty vec (inherits real OS HOME/keychain).
/// - For `isolated_home == true`: sets `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` and overrides `HOME`
///   (plus XDG dirs on Unix, D-Bus isolation on Linux, and `USERPROFILE` on Windows, intentionally
///   leaving `APPDATA`/`LOCALAPPDATA` untouched so browsers launched during OAuth use the user's
///   real browser profile) so `agy` uses its per-HOME file token store without ever reading or
///   overwriting the shared OS keychain / Credential Manager.
pub fn env_overrides_for_account(account: &AccountProfile) -> Result<Vec<(String, String)>> {
    if !account.isolated_home {
        return Ok(Vec::new());
    }
    let home = account_home_dir(&account.id);
    env_overrides_for_isolated_home(&home)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailoverReason {
    QuotaOrRateLimit,
    AuthFailure,
    CapacityOrOverloaded,
}

impl FailoverReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::QuotaOrRateLimit => "quota/rate limit",
            Self::AuthFailure => "authentication failure",
            Self::CapacityOrOverloaded => "service overloaded",
        }
    }

    pub fn default_cooldown_secs(self, configured_default: u64) -> u64 {
        let base = configured_default.clamp(MIN_COOLDOWN_SECS, MAX_COOLDOWN_SECS);
        match self {
            Self::QuotaOrRateLimit => base,
            Self::AuthFailure => base.max(AUTH_FAILURE_COOLDOWN_SECS),
            Self::CapacityOrOverloaded => base.min(TRANSIENT_OVERLOAD_COOLDOWN_SECS),
        }
    }
}

const RECENT_STDERR_MARKER: &str = "\nRecent agy stderr:\n";

fn contains_ascii_token(haystack: &str, token: &str) -> bool {
    let bytes = haystack.as_bytes();
    let tlen = token.len();
    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(token) {
        let start = offset + rel;
        let end = start + tlen;
        let prev_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let next_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if prev_ok && next_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn is_generic_transport_failure(lower: &str) -> bool {
    [
        "process exited",
        "exited unexpectedly",
        "channel dropped",
        "stdin closed",
        "broken pipe",
        "unexpected eof",
        "closed unexpectedly",
        "terminated unexpectedly",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
        || contains_ascii_token(lower, "eof")
}

/// Detect whether an error indicates the underlying `agy acp` process or stdio RPC transport died
/// or was shut down/replaced mid-request (e.g. `-32099: agy acp process exited unexpectedly`,
/// `-32000: ACP connection shut down`, broken pipe, dropped channel).
///
/// Inspects only the primary error (before `\nRecent agy stderr:\n`) so unrelated stderr lines
/// never misclassify normal API/client errors as transport loss.
pub(crate) fn is_acp_transport_loss_error(message: &str) -> bool {
    let primary = match message.split_once(RECENT_STDERR_MARKER) {
        Some((head, _)) => head,
        None => message,
    };
    let lower = primary.to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    is_generic_transport_failure(&lower)
        || [
            "acp connection shut down",
            "acp connection dropped",
            "acp prompt worker terminated",
            "(code -32099)",
        ]
        .iter()
        .any(|pat| lower.contains(pat))
}

fn classify_failover_text(lower: &str) -> Option<FailoverReason> {
    if lower.is_empty() {
        return None;
    }

    // Never fail over on user aborts or invalid/oversized prompts.
    for non_failover in [
        "aborted",
        "cancelled",
        "canceled",
        "invalid_argument",
        "invalid argument",
        "context length",
        "maximum context",
        "input token count exceeds",
        "prompt is too long",
        "request payload size exceeds",
        "http 400",
        "status 400",
        "bad request",
    ] {
        if lower.contains(non_failover) {
            return None;
        }
    }

    // Quota / rate-limit errors.
    if contains_ascii_token(lower, "429")
        || [
            "resource_exhausted",
            "resource exhausted",
            "too many requests",
            "rate limit",
            "rate_limit",
            "ratelimit",
            "quota exceeded",
            "quota_exceeded",
            "quota exhausted",
            "quota_exhausted",
            "quota reached",
            "quota will reset",
            "exhausted your capacity",
            "upgrade your subscription to increase your limits",
            "daily limit",
            "daily quota",
            "quota per day",
            "insufficient quota",
            "no quota",
            "weekly limit",
            "five hour limit",
            "5-hour limit",
            "5 hour limit",
            "usage limit",
            "out of quota",
            "limit reached",
            "credit balance",
        ]
        .iter()
        .any(|pat| lower.contains(pat))
    {
        return Some(FailoverReason::QuotaOrRateLimit);
    }

    // Auth / account-state failures.
    for auth_pat in [
        "authentication required",
        "auth_required",
        "not logged into antigravity",
        "not signed in",
        "run 'agy login'",
        "please sign in",
        "please log in",
        "unauthenticated",
        "invalid_grant",
        "token expired",
        "token has been expired",
        "auth_revoked",
        "token revoked",
        "ineligible tier",
        "account suspended",
        "account disabled",
        "http 401",
        "status 401",
        "401 unauthorized",
        "http 403",
        "status 403",
        "403 forbidden",
        "stored credentials are invalid",
        "error getting token source",
    ] {
        if lower.contains(auth_pat) {
            return Some(FailoverReason::AuthFailure);
        }
    }

    // Temporary capacity / overload errors that can succeed on another account/tier.
    for cap_pat in [
        "http 503",
        "status 503",
        "503 service unavailable",
        "model is overloaded",
        "server overloaded",
        "temporarily overloaded",
        "experiencing high traffic",
        "capacity exhausted",
        "no capacity available",
        "resource temporarily unavailable",
    ] {
        if lower.contains(cap_pat) {
            return Some(FailoverReason::CapacityOrOverloaded);
        }
    }

    None
}

/// Classify whether an ACP/API error warrants automatic failover to another account.
///
/// Explicitly returns `None` for user cancellations and client/input errors (e.g. context length
/// or invalid argument) where switching accounts cannot fix the request.
///
/// Splits off any trailing `\nRecent agy stderr:\n` tail first so stale stderr lines never falsely
/// trigger failover or mask a real 429/401/503 in the primary error; stderr is only inspected when
/// the primary error is a generic process/transport failure.
pub fn classify_failover_error(message: &str) -> Option<FailoverReason> {
    let (primary, stderr_tail) = match message.split_once(RECENT_STDERR_MARKER) {
        Some((head, tail)) => (head, Some(tail)),
        None => (message, None),
    };
    let primary_lower = primary.to_ascii_lowercase();
    if let Some(reason) = classify_failover_text(&primary_lower) {
        return Some(reason);
    }
    if let Some(tail) = stderr_tail
        && is_generic_transport_failure(&primary_lower)
    {
        return classify_failover_text(&tail.to_ascii_lowercase());
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineAcpErrorKind {
    /// Explicit `agy acp` error-step banner (`"\n⚠ <error>\n"` / `"⚠ <error>"`).
    WarningBanner,
    /// Bare standalone provider error banner without `⚠` prefix (only honored when no prior
    /// turn content and zero model output/thought tokens were emitted).
    BareBanner,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineAcpError {
    pub kind: InlineAcpErrorKind,
    pub message: String,
    pub reason: FailoverReason,
}

const BARE_INLINE_ERROR_PREFIXES: &[&str] = &[
    "individual quota reached",
    "model quota reached",
    "third-party quota reached",
    "5-hour usage limit reached",
    "5-hour third-party usage limit reached",
    "five hour limit",
    "weekly limit",
    "you have exhausted your capacity",
    "quota exceeded",
    "quota_exceeded",
    "quota exhausted",
    "quota_exhausted",
    "resource_exhausted",
    "resource exhausted",
    "too many requests",
    "rate limit",
    "rate_limit",
    "our servers are experiencing high traffic",
    "http 429",
    "status 429",
    "429 ",
    "http 401",
    "status 401",
    "401 ",
    "http 403",
    "status 403",
    "403 ",
    "http 503",
    "status 503",
    "503 ",
    "authentication required",
    "auth_required",
    "not logged into antigravity",
    "you are not logged into antigravity",
    "not signed in",
    "error getting token source",
    "model is overloaded",
    "server overloaded",
    "acp rpc error",
    "error:",
];

/// Detect an `agy acp` Cortex error step emitted inline as an `agent_message_chunk`
/// (e.g. `"\n⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h29m44s.\n"`).
///
/// `agy acp` renders `CortexStepErrorMessage` steps as `"\n⚠ <message>\n"` `agent_message_chunk`
/// notifications and finishes `session/prompt` with `stopReason: "end_turn"` instead of returning
/// a JSON-RPC error. Returns `Some(InlineAcpError)` only when the chunk matches a failover-worthy
/// provider error banner, avoiding false positives on normal assistant prose.
pub fn classify_inline_acp_error_chunk(text: &str) -> Option<InlineAcpError> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 2000 || trimmed.contains("```") {
        return None;
    }

    if let Some(after_warn) = trimmed.strip_prefix('⚠') {
        let after_vs = after_warn.strip_prefix('\u{fe0f}').unwrap_or(after_warn);
        let has_ws_sep = after_vs.starts_with(char::is_whitespace);
        if has_ws_sep {
            let body = after_vs.trim();
            if body.is_empty() || body.contains("\n#") {
                return None;
            }
            if let Some(reason) = classify_failover_error(body) {
                return Some(InlineAcpError {
                    kind: InlineAcpErrorKind::WarningBanner,
                    message: body.to_string(),
                    reason,
                });
            }
        }
        return None;
    }

    // Standalone bare error banner without `⚠`: keep strict bounds to avoid matching prose.
    if trimmed.len() > 600 || trimmed.contains("\n\n") || trimmed.contains("\n#") {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if !BARE_INLINE_ERROR_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return None;
    }
    let reason = classify_failover_error(trimmed)?;
    Some(InlineAcpError {
        kind: InlineAcpErrorKind::BareBanner,
        message: trimmed.to_string(),
        reason,
    })
}

/// Extract a cooldown hint in seconds from error text (e.g. "retry after 45s", "in 2m",
/// "Resets in 3h29m44s.", "reset after 2h15m", "try again in a minute", "retry-after: 120").
pub fn parse_retry_after_secs(message: &str) -> Option<u64> {
    let lower = message.to_ascii_lowercase();
    for marker in [
        "retry-after:",
        "retry-after ",
        "retry after ",
        "retry in ",
        "try again in ",
        "resets in ",
        "reset in ",
        "resets after ",
        "reset after ",
        "wait ",
    ] {
        if let Some(pos) = lower.find(marker) {
            let rest = lower[pos + marker.len()..].trim_start();
            if let Some(secs) = parse_leading_duration_secs(rest) {
                return Some(secs.clamp(MIN_COOLDOWN_SECS, MAX_COOLDOWN_SECS));
            }
        }
    }
    None
}

fn duration_unit_secs(unit_word: &str, val: u64) -> Option<u64> {
    match unit_word {
        "ms" | "millisecond" | "milliseconds" => Some(val.div_ceil(1000)),
        "s" | "sec" | "secs" | "second" | "seconds" => Some(val),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(val.saturating_mul(60)),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(val.saturating_mul(3600)),
        "d" | "day" | "days" => Some(val.saturating_mul(86_400)),
        _ => None,
    }
}

fn parse_leading_duration_secs(s: &str) -> Option<u64> {
    if let Some(rest) = s.strip_prefix("a ").or_else(|| s.strip_prefix("an ")) {
        let word = rest
            .trim_start()
            .split(|c: char| !c.is_ascii_alphabetic())
            .next()
            .unwrap_or("");
        return duration_unit_secs(word, 1);
    }

    let mut cur = s;
    let mut total_secs: u64 = 0;
    let mut parsed_any = false;

    loop {
        let trimmed = cur.trim_start();
        let bytes = trimmed.as_bytes();
        let mut i = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == 0 {
            break;
        }
        let val: u64 = trimmed[..i].parse().ok()?;
        let after_num = trimmed[i..].trim_start();
        let mut u_end = 0;
        let abytes = after_num.as_bytes();
        while u_end < abytes.len() && abytes[u_end].is_ascii_alphabetic() {
            u_end += 1;
        }
        let unit_word = &after_num[..u_end];

        if let Some(seg_secs) = duration_unit_secs(unit_word, val) {
            total_secs = total_secs.saturating_add(seg_secs);
            parsed_any = true;
            cur = &after_num[u_end..];
            // Continue for compound durations like "3h29m44s" or "2h 15m"
            continue;
        }

        if !parsed_any {
            // Bare integer or unrecognized trailing word on the first segment -> seconds
            return Some(val);
        }
        break;
    }

    parsed_any.then_some(total_secs)
}

#[derive(Debug, Clone)]
pub struct AccountHealthEntry {
    pub cooldown_until: Option<Instant>,
    pub last_reason: Option<FailoverReason>,
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountHealthSnapshot {
    pub in_cooldown: bool,
    pub cooldown_remaining_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_reason: Option<FailoverReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
}

#[derive(Debug, Default)]
pub struct AccountHealthTracker {
    entries: HashMap<String, AccountHealthEntry>,
}

impl AccountHealthTracker {
    pub fn record_failure(
        &mut self,
        account_id: &str,
        reason: FailoverReason,
        err_msg: &str,
        configured_cooldown_secs: u64,
        now: Instant,
    ) -> u64 {
        let cooldown_secs = parse_retry_after_secs(err_msg)
            .unwrap_or_else(|| reason.default_cooldown_secs(configured_cooldown_secs));
        let entry = self
            .entries
            .entry(account_id.to_string())
            .or_insert_with(|| AccountHealthEntry {
                cooldown_until: None,
                last_reason: None,
                last_error: None,
                consecutive_failures: 0,
            });
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        entry.cooldown_until = Some(now + Duration::from_secs(cooldown_secs));
        entry.last_reason = Some(reason);
        entry.last_error = Some(truncate_error(err_msg, 240));
        cooldown_secs
    }

    pub fn record_success(&mut self, account_id: &str) {
        self.entries.remove(account_id);
    }

    pub fn clear(&mut self, account_id: &str) {
        self.entries.remove(account_id);
    }

    /// Clear cooldown state only when the recorded failure was `AuthFailure` (e.g. after a live
    /// `agy login --status` probe confirms the account is signed in again externally).
    pub fn clear_if_auth_failure(&mut self, account_id: &str) {
        if self
            .entries
            .get(account_id)
            .and_then(|e| e.last_reason)
            == Some(FailoverReason::AuthFailure)
        {
            self.entries.remove(account_id);
        }
    }

    pub fn cooldown_remaining_secs(&self, account_id: &str, now: Instant) -> u64 {
        self.entries
            .get(account_id)
            .and_then(|e| e.cooldown_until)
            .and_then(|until| until.checked_duration_since(now))
            .map(|d| d.as_secs().max(u64::from(d.subsec_nanos() > 0)))
            .unwrap_or(0)
    }

    pub fn snapshot(&self, account_id: &str, now: Instant) -> AccountHealthSnapshot {
        let rem = self.cooldown_remaining_secs(account_id, now);
        match self.entries.get(account_id) {
            Some(e) => AccountHealthSnapshot {
                in_cooldown: rem > 0,
                cooldown_remaining_secs: rem,
                last_reason: e.last_reason,
                last_error: e.last_error.clone(),
                consecutive_failures: e.consecutive_failures,
            },
            None => AccountHealthSnapshot {
                in_cooldown: false,
                cooldown_remaining_secs: 0,
                last_reason: None,
                last_error: None,
                consecutive_failures: 0,
            },
        }
    }

    /// Pick the next eligible enabled account after `current_id` in round-robin order,
    /// excluding any IDs in `tried`.
    ///
    /// Prefers accounts NOT currently in cooldown; if every remaining untried account is in
    /// cooldown, picks the one whose cooldown expires soonest so a turn still attempts every
    /// enabled account at most once before failing.
    pub fn pick_next_candidate(
        &self,
        accounts: &[AccountProfile],
        current_id: &str,
        tried: &HashSet<String>,
        now: Instant,
    ) -> Option<String> {
        let enabled: Vec<&AccountProfile> = accounts.iter().filter(|a| !a.disabled).collect();
        if enabled.is_empty() {
            return None;
        }

        let start_idx = enabled
            .iter()
            .position(|a| a.id == current_id)
            .map(|idx| (idx + 1) % enabled.len())
            .unwrap_or(0);

        let ordered: Vec<&AccountProfile> = (0..enabled.len())
            .map(|offset| enabled[(start_idx + offset) % enabled.len()])
            .filter(|a| !tried.contains(&a.id))
            .collect();

        if ordered.is_empty() {
            return None;
        }

        // 1. Prefer the first untried account that is NOT in cooldown.
        if let Some(healthy) = ordered
            .iter()
            .find(|a| self.cooldown_remaining_secs(&a.id, now) == 0)
        {
            return Some(healthy.id.clone());
        }

        // 2. Otherwise pick the untried account whose cooldown expires soonest,
        //    excluding accounts cooled down specifically for AuthFailure.
        ordered
            .into_iter()
            .filter(|a| {
                self.entries.get(&a.id).and_then(|e| e.last_reason)
                    != Some(FailoverReason::AuthFailure)
            })
            .min_by_key(|a| self.cooldown_remaining_secs(&a.id, now))
            .map(|a| a.id.clone())
    }

    pub fn record_failure_and_pick_next(
        &mut self,
        failure: AccountFailure<'_>,
        accounts: &[AccountProfile],
        tried: &HashSet<String>,
        now: Instant,
    ) -> (u64, Option<String>) {
        let cooldown_secs = self.record_failure(
            failure.account_id,
            failure.reason,
            failure.err_msg,
            failure.default_cooldown_secs,
            now,
        );
        let next = self.pick_next_candidate(accounts, failure.account_id, tried, now);
        (cooldown_secs, next)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AccountFailure<'a> {
    pub account_id: &'a str,
    pub reason: FailoverReason,
    pub err_msg: &'a str,
    pub default_cooldown_secs: u64,
}

fn truncate_error(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountAuthProbe {
    pub signed_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub raw_output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QuotaEntry {
    pub model_group: String,
    pub window: String,
    pub remaining: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

/// Parse `agy login --status` stdout/stderr.
/// Example: `Signed in as user@gmail.com (Google OAuth).`
pub fn parse_agy_login_status(stdout: &str, stderr: &str, success: bool) -> AccountAuthProbe {
    let combined = if stdout.trim().is_empty() {
        stderr.trim().to_string()
    } else {
        stdout.trim().to_string()
    };

    if !success {
        return AccountAuthProbe {
            signed_in: false,
            email: None,
            method: None,
            raw_output: combined,
        };
    }

    let mut email = None;
    let mut method = None;
    let mut found_signed_in_line = false;

    for line in combined.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("signed in as ") {
            let rest = trimmed["signed in as ".len()..]
                .trim()
                .trim_end_matches('.');
            found_signed_in_line = true;
            if let Some((left, right)) = rest.split_once('(') {
                let e = left.trim();
                if !e.is_empty() {
                    email = Some(e.to_string());
                }
                let m = right.trim().trim_end_matches(')').trim();
                if !m.is_empty() {
                    method = Some(m.to_string());
                }
            } else if !rest.is_empty() {
                email = Some(rest.to_string());
            }
            break;
        }
    }

    if !found_signed_in_line {
        let lower_combined = combined.to_ascii_lowercase();
        if lower_combined.contains("not signed in")
            || lower_combined.contains("not logged in")
            || lower_combined.contains("logged out")
        {
            return AccountAuthProbe {
                signed_in: false,
                email: None,
                method: None,
                raw_output: combined,
            };
        }
    }

    AccountAuthProbe {
        signed_in: true,
        email,
        method,
        raw_output: combined,
    }
}

/// Parse tab-delimited `agy usage` output.
/// Example row: `Gemini Models\tWeekly Limit Remaining\t87%\t2026-12-23T10:49:59Z`
pub fn parse_agy_usage_output(stdout: &str) -> Vec<QuotaEntry> {
    let mut rows = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').map(str::trim).collect();
        if parts.len() >= 3 && !parts[0].is_empty() && !parts[2].is_empty() {
            let resets_at = parts
                .get(3)
                .copied()
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            rows.push(QuotaEntry {
                model_group: parts[0].to_string(),
                window: parts[1].to_string(),
                remaining: parts[2].to_string(),
                resets_at,
            });
        }
    }
    rows
}

/// Probe `agy login --status` using explicit environment overrides.
async fn probe_status_with_env(
    agy_bin: &Path,
    env: &[(String, String)],
) -> Result<AccountAuthProbe> {
    let mut cmd = Command::new(agy_bin);
    cmd.args(["login", "--status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let output = tokio::time::timeout(PROBE_TIMEOUT, cmd.output())
        .await
        .context("timed out probing `agy login --status`")?
        .with_context(|| format!("failed to execute {} login --status", agy_bin.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    Ok(parse_agy_login_status(&stdout, &stderr, output.status.success()))
}

/// Probe `agy login --status` for a specific account profile without disturbing any other account.
pub async fn probe_account_status(
    agy_bin: &Path,
    account: &AccountProfile,
) -> Result<AccountAuthProbe> {
    let env = env_overrides_for_account(account)?;
    probe_status_with_env(agy_bin, &env).await
}

/// Probe `agy usage` for a specific account profile.
pub async fn probe_account_usage(
    agy_bin: &Path,
    account: &AccountProfile,
) -> Result<Vec<QuotaEntry>> {
    let env = env_overrides_for_account(account)?;
    let mut cmd = Command::new(agy_bin);
    cmd.arg("usage")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let output = tokio::time::timeout(PROBE_TIMEOUT, cmd.output())
        .await
        .context("timed out running `agy usage`")?
        .with_context(|| format!("failed to execute {} usage", agy_bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let msg = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        bail!(
            "agy usage failed for account '{}': {}",
            account.id,
            if msg.is_empty() { "unknown error" } else { msg }
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_agy_usage_output(&stdout))
}

/// Run interactive `agy login [--no-browser]` in the terminal for a specific account (CLI mode).
pub async fn run_cli_login(
    cfg: &PluginConfig,
    account: &AccountProfile,
    no_browser: bool,
) -> Result<AccountAuthProbe> {
    let bin = cfg.resolve_agy_bin()?;
    let env = env_overrides_for_account(account)?;
    let mut cmd = Command::new(&bin);
    cmd.arg("login");
    if no_browser {
        cmd.arg("--no-browser");
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let status = cmd
        .status()
        .await
        .with_context(|| format!("failed to run {} login", bin.display()))?;
    if !status.success() {
        bail!("`agy login` exited with status {status}");
    }
    probe_account_status(&bin, account).await
}

/// Run browser-based Google OAuth via `agy login` using explicit environment overrides.
async fn run_browser_oauth_login_with_env(
    agy_bin: &Path,
    env: &[(String, String)],
    label: &str,
) -> Result<AccountAuthProbe> {
    let mut cmd = Command::new(agy_bin);
    cmd.arg("login")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in env {
        cmd.env(k, v);
    }

    let output = tokio::time::timeout(OAUTH_LOGIN_TIMEOUT, cmd.output())
        .await
        .context("Google sign-in timed out after 3 minutes")?
        .with_context(|| format!("failed to execute {} login", agy_bin.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exited with status {}", output.status)
        };
        bail!("Google sign-in failed: {detail}");
    }

    let probe = probe_status_with_env(agy_bin, env).await?;
    if !probe.signed_in {
        bail!("Google sign-in completed, but account '{label}' is still not signed in");
    }
    Ok(probe)
}

/// Run browser-based Google OAuth via `agy login` without needing a TTY on stdin.
/// Used by the IPC sidecar for `oauth-personal` instead of ACP's embedded `/onboarding` SPA.
pub async fn run_browser_oauth_login(
    agy_bin: &Path,
    account: &AccountProfile,
) -> Result<AccountAuthProbe> {
    let env = env_overrides_for_account(account)?;
    run_browser_oauth_login_with_env(agy_bin, &env, &account.id).await
}

/// Run browser-based Google OAuth in a staging isolated home directory (before final account ID is known).
pub async fn run_browser_oauth_login_in_home(
    agy_bin: &Path,
    home: &Path,
) -> Result<AccountAuthProbe> {
    let env = env_overrides_for_isolated_home(home)?;
    run_browser_oauth_login_with_env(agy_bin, &env, "new account").await
}

/// Run `agy logout` for a specific account (CLI mode).
pub async fn run_cli_logout(cfg: &PluginConfig, account: &AccountProfile) -> Result<()> {
    let bin = cfg.resolve_agy_bin()?;
    let env = env_overrides_for_account(account)?;
    let mut cmd = Command::new(&bin);
    cmd.arg("logout")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let output = tokio::time::timeout(PROBE_TIMEOUT, cmd.output())
        .await
        .context("timed out running `agy logout`")?
        .with_context(|| format!("failed to run {} logout", bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("`agy logout` failed: {}", stderr.trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_id_validation() {
        assert_eq!(validate_account_id("work").unwrap(), "work");
        assert_eq!(validate_account_id("  Work_1-alt ").unwrap(), "work_1-alt");
        assert_eq!(validate_account_id("bob.dev").unwrap(), "bob.dev");
        assert!(validate_account_id("").is_err());
        assert!(validate_account_id("../etc").is_err());
        assert!(validate_account_id("a..b").is_err());
        assert!(validate_account_id("trailing.").is_err());
        assert!(validate_account_id(".leading").is_err());
        assert!(validate_account_id("-leading-dash").is_err());
        assert!(validate_account_id("bad space").is_err());
        assert!(validate_account_id(&"a".repeat(33)).is_err());
        // Windows reserved device names must be rejected
        assert!(validate_account_id("con").is_err());
        assert!(validate_account_id("NUL").is_err());
        assert!(validate_account_id("com1").is_err());
        assert!(validate_account_id("lpt9").is_err());
        assert!(validate_account_id("aux.dev").is_err());
    }

    #[test]
    fn derive_account_id_uses_email_local_part_and_disambiguates() {
        let mut existing = HashSet::from(["default".to_string()]);
        assert_eq!(
            derive_account_id_from_email(Some("bob@gmail.com"), &existing),
            "bob"
        );
        assert_eq!(
            derive_account_id_from_email(Some("Bob.Dev@gmail.com"), &existing),
            "bob.dev"
        );
        assert_eq!(
            derive_account_id_from_email(Some("alice+work@gmail.com"), &existing),
            "alice-work"
        );

        existing.insert("bob".to_string());
        assert_eq!(
            derive_account_id_from_email(Some("bob@company.com"), &existing),
            "bob-company"
        );
        assert_eq!(
            derive_account_id_from_email(Some("bob@gmail.com"), &existing),
            "bob-2"
        );
        assert_eq!(derive_account_id_from_email(None, &existing), "account-2");
    }

    #[test]
    fn failover_error_classification_covers_quota_auth_and_excludes_client_errors() {
        assert_eq!(
            classify_failover_error("HTTP 429 RESOURCE_EXHAUSTED: quota exceeded"),
            Some(FailoverReason::QuotaOrRateLimit)
        );
        assert_eq!(
            classify_failover_error("Five Hour Limit Remaining: 0% — usage limit reached"),
            Some(FailoverReason::QuotaOrRateLimit)
        );
        assert_eq!(
            classify_failover_error("ACP RPC error (-32000): Authentication required"),
            Some(FailoverReason::AuthFailure)
        );
        assert_eq!(
            classify_failover_error("error getting token source: You are not logged into Antigravity."),
            Some(FailoverReason::AuthFailure)
        );
        assert_eq!(
            classify_failover_error("HTTP 503 Service Unavailable: model is overloaded"),
            Some(FailoverReason::CapacityOrOverloaded)
        );
        assert_eq!(
            classify_failover_error(
                "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h29m44s."
            ),
            Some(FailoverReason::QuotaOrRateLimit)
        );
        assert_eq!(
            classify_failover_error("Model quota reached. Your quota will reset after 2h15m."),
            Some(FailoverReason::QuotaOrRateLimit)
        );
        assert_eq!(
            classify_failover_error("third-party quota reached"),
            Some(FailoverReason::QuotaOrRateLimit)
        );
        assert_eq!(
            classify_failover_error("You have exhausted your capacity on this model."),
            Some(FailoverReason::QuotaOrRateLimit)
        );
        assert_eq!(
            classify_failover_error(
                "Our servers are experiencing high traffic right now, please try again in a minute."
            ),
            Some(FailoverReason::CapacityOrOverloaded)
        );

        // Must NOT trigger failover
        assert_eq!(classify_failover_error("Aborted"), None);
        assert_eq!(classify_failover_error("Request cancelled by user"), None);
        assert_eq!(
            classify_failover_error("HTTP 400 INVALID_ARGUMENT: the input token count exceeds the maximum"),
            None
        );
        assert_eq!(
            classify_failover_error("context length exceeded"),
            None
        );
    }

    #[test]
    fn retry_after_parser_handles_units_and_clamping() {
        assert_eq!(parse_retry_after_secs("HTTP 429: retry after 45s"), Some(45));
        assert_eq!(parse_retry_after_secs("Please try again in 3m."), Some(180));
        assert_eq!(parse_retry_after_secs("Retry-After: 5"), Some(MIN_COOLDOWN_SECS));
        assert_eq!(parse_retry_after_secs("wait 10 hours"), Some(MAX_COOLDOWN_SECS));
        assert_eq!(
            parse_retry_after_secs(
                "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 12m34s."
            ),
            Some(754)
        );
        assert_eq!(
            parse_retry_after_secs(
                "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h29m44s."
            ),
            Some(MAX_COOLDOWN_SECS)
        );
        assert_eq!(
            parse_retry_after_secs("Your quota will reset after 45m10s."),
            Some(2710)
        );
        assert_eq!(
            parse_retry_after_secs(
                "Our servers are experiencing high traffic right now, please try again in a minute."
            ),
            Some(60)
        );
        assert_eq!(parse_retry_after_secs("no hint here"), None);
    }

    #[test]
    fn inline_acp_error_classifier_matches_banners_and_ignores_normal_prose() {
        let warn_banner = classify_inline_acp_error_chunk(
            "\n⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h29m44s.\n",
        )
        .expect("should match agy warning banner");
        assert_eq!(warn_banner.kind, InlineAcpErrorKind::WarningBanner);
        assert_eq!(warn_banner.reason, FailoverReason::QuotaOrRateLimit);
        assert_eq!(
            warn_banner.message,
            "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h29m44s."
        );

        let bare_banner = classify_inline_acp_error_chunk(
            "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h29m44s.",
        )
        .expect("should match standalone bare quota banner");
        assert_eq!(bare_banner.kind, InlineAcpErrorKind::BareBanner);
        assert_eq!(bare_banner.reason, FailoverReason::QuotaOrRateLimit);

        // Must NOT match normal warnings or prose discussing quota errors.
        assert_eq!(
            classify_inline_acp_error_chunk("\n⚠ Warning: uncommitted changes in workspace.\n"),
            None
        );
        assert_eq!(
            classify_inline_acp_error_chunk(
                "The error 'Individual quota reached' occurs when your 5-hour quota is exhausted."
            ),
            None
        );
        assert_eq!(
            classify_inline_acp_error_chunk(
                "⚠ Quota exceeded:\n```text\nHTTP 429\n```"
            ),
            None
        );
    }

    #[test]
    fn health_tracker_round_robin_prefers_healthy_then_earliest_cooldown() {
        let accounts = vec![
            AccountProfile::default_system(),
            AccountProfile::new_isolated("work").unwrap(),
            AccountProfile::new_isolated("backup").unwrap(),
            AccountProfile {
                id: "off".to_string(),
                isolated_home: true,
                email: None,
                tier_name: None,
                disabled: true,
            },
        ];

        let mut tracker = AccountHealthTracker::default();
        let now = Instant::now();
        tracker.record_failure("default", FailoverReason::QuotaOrRateLimit, "429", 300, now);

        let mut tried = HashSet::new();
        tried.insert("default".to_string());

        // Should skip disabled "off" and pick healthy "work".
        let next = tracker.pick_next_candidate(&accounts, "default", &tried, now);
        assert_eq!(next.as_deref(), Some("work"));

        // Put "work" in longer cooldown (600s) and "backup" in shorter cooldown (60s).
        tracker.record_failure("work", FailoverReason::AuthFailure, "401", 300, now);
        tracker.record_failure(
            "backup",
            FailoverReason::CapacityOrOverloaded,
            "503 service unavailable",
            300,
            now,
        );
        // When both untried accounts are in cooldown, picks earliest expiry ("backup").
        let next2 = tracker.pick_next_candidate(&accounts, "default", &tried, now);
        assert_eq!(next2.as_deref(), Some("backup"));

        // Once all enabled accounts have been tried, returns None.
        tried.insert("work".to_string());
        tried.insert("backup".to_string());
        assert_eq!(
            tracker.pick_next_candidate(&accounts, "backup", &tried, now),
            None
        );
    }

    #[test]
    fn login_status_and_usage_parsers() {
        let ok = parse_agy_login_status(
            "Signed in as bob.dev@gmail.com (Google OAuth).\n",
            "",
            true,
        );
        assert!(ok.signed_in);
        assert_eq!(ok.email.as_deref(), Some("bob.dev@gmail.com"));
        assert_eq!(ok.method.as_deref(), Some("Google OAuth"));

        let err = parse_agy_login_status("", "Error: not signed in; run 'agy login' to sign in", false);
        assert!(!err.signed_in);
        assert_eq!(err.email, None);

        let usage = parse_agy_usage_output(
            "Gemini Models\tWeekly Limit Remaining\t87%\t2026-12-23T10:49:59Z\n\
             Claude and GPT models\tFive Hour Limit Remaining\t100%\t\n",
        );
        assert_eq!(usage.len(), 2);
        assert_eq!(usage[0].model_group, "Gemini Models");
        assert_eq!(usage[0].remaining, "87%");
        assert_eq!(usage[0].resets_at.as_deref(), Some("2026-12-23T10:49:59Z"));
        assert_eq!(usage[1].resets_at, None);
    }

    #[test]
    fn env_overrides_isolate_token_storage_for_named_accounts() {
        let default_acct = AccountProfile::default_system();
        assert!(env_overrides_for_account(&default_acct).unwrap().is_empty());

        let work = AccountProfile::new_isolated("work-env-test").unwrap();
        let env = env_overrides_for_account(&work).unwrap();
        let map: HashMap<String, String> = env.into_iter().collect();
        assert_eq!(
            map.get("AGY_CLI_FORCE_FILE_TOKEN_STORAGE").map(String::as_str),
            Some("1")
        );
        let expected_home = account_home_dir("work-env-test").display().to_string();
        assert_eq!(map.get("HOME").map(String::as_str), Some(expected_home.as_str()));
        assert!(!map.contains_key("APPDATA"));
        assert!(!map.contains_key("LOCALAPPDATA"));
        #[cfg(windows)]
        assert_eq!(
            map.get("USERPROFILE").map(String::as_str),
            Some(expected_home.as_str())
        );

        // Clean up test directory if created under state_dir.
        let _ = remove_dir_all_resilient(&account_root_dir("work-env-test"));
    }

    #[test]
    fn login_status_parser_scans_all_lines_and_detects_signed_out_on_exit_zero() {
        let with_warnings = parse_agy_login_status(
            "Warning: experimental flag enabled\nSigned in as alice@example.com (Google OAuth).\n",
            "",
            true,
        );
        assert!(with_warnings.signed_in);
        assert_eq!(with_warnings.email.as_deref(), Some("alice@example.com"));
        assert_eq!(with_warnings.method.as_deref(), Some("Google OAuth"));

        let signed_out_zero = parse_agy_login_status("Not signed in.\n", "", true);
        assert!(!signed_out_zero.signed_in);
        assert_eq!(signed_out_zero.email, None);

        let logged_out_zero = parse_agy_login_status("Status: user is logged out", "", true);
        assert!(!logged_out_zero.signed_in);

        let not_logged_in_zero = parse_agy_login_status("You are not logged in", "", true);
        assert!(!not_logged_in_zero.signed_in);
    }

    #[test]
    fn failover_classifier_handles_stderr_tail_and_429_boundaries() {
        // Stale "aborted" or "bad request" in stderr must NOT suppress a primary 429/401/503.
        assert_eq!(
            classify_failover_error(
                "HTTP 429 Too Many Requests\nRecent agy stderr:\nprevious request aborted\nHTTP 400 bad request"
            ),
            Some(FailoverReason::QuotaOrRateLimit)
        );
        // Stale 429 in stderr must NOT trigger failover for a non-transport primary error.
        assert_eq!(
            classify_failover_error(
                "Schema validation failed\nRecent agy stderr:\nHTTP 429 RESOURCE_EXHAUSTED"
            ),
            None
        );
        // Primary user abort must NOT fail over even if stderr had a 429.
        assert_eq!(
            classify_failover_error("Aborted\nRecent agy stderr:\nHTTP 429 RESOURCE_EXHAUSTED"),
            None
        );
        // Generic transport/process failure DOES fall back to stderr.
        assert_eq!(
            classify_failover_error(
                "agy acp process exited (status: 1)\nRecent agy stderr:\nYou are not logged into Antigravity."
            ),
            Some(FailoverReason::AuthFailure)
        );
        assert_eq!(
            classify_failover_error(
                "ACP channel dropped (unexpected EOF)\nRecent agy stderr:\nHTTP 503 Service Unavailable"
            ),
            Some(FailoverReason::CapacityOrOverloaded)
        );

        // 429 word/token boundary checks: must NOT match ports or line numbers.
        assert_eq!(classify_failover_error("connect tcp 127.0.0.1:4290 failed"), None);
        assert_eq!(classify_failover_error("parse error at line 4291"), None);
        assert_eq!(classify_failover_error("error code 1429"), None);
        assert_eq!(classify_failover_error("status=429"), Some(FailoverReason::QuotaOrRateLimit));
        assert_eq!(classify_failover_error("(429)"), Some(FailoverReason::QuotaOrRateLimit));
    }

    #[test]
    fn retry_after_parser_does_not_misparsed_m_words_as_minutes() {
        assert_eq!(parse_retry_after_secs("wait 30 max"), Some(30));
        assert_eq!(parse_retry_after_secs("retry after 45 more"), Some(45));
        assert_eq!(parse_retry_after_secs("wait 20 messages"), Some(20));
        assert_eq!(parse_retry_after_secs("retry in 2 mins"), Some(120));
        assert_eq!(parse_retry_after_secs("retry in 2 minutes"), Some(120));
        assert_eq!(parse_retry_after_secs("retry in 1 minute"), Some(60));
    }

    #[test]
    fn pick_next_candidate_skips_auth_failure_cooldown_fallback() {
        let accounts = vec![
            AccountProfile::default_system(),
            AccountProfile::new_isolated("bad_auth").unwrap(),
            AccountProfile::new_isolated("rate_limited").unwrap(),
        ];
        let mut tracker = AccountHealthTracker::default();
        let now = Instant::now();
        tracker.record_failure("default", FailoverReason::QuotaOrRateLimit, "429", 300, now);
        // bad_auth has shorter cooldown (30s) than rate_limited (300s), but it's an AuthFailure.
        tracker.record_failure(
            "bad_auth",
            FailoverReason::AuthFailure,
            "401 retry after 30s",
            300,
            now,
        );
        tracker.record_failure(
            "rate_limited",
            FailoverReason::QuotaOrRateLimit,
            "429",
            300,
            now,
        );

        let mut tried = HashSet::from(["default".to_string()]);
        // Must pick rate_limited, NOT bad_auth.
        assert_eq!(
            tracker
                .pick_next_candidate(&accounts, "default", &tried, now)
                .as_deref(),
            Some("rate_limited")
        );

        // Once only bad_auth remains in AuthFailure cooldown, must return None.
        tried.insert("rate_limited".to_string());
        assert_eq!(
            tracker.pick_next_candidate(&accounts, "rate_limited", &tried, now),
            None
        );

        // External sign-in confirmation clears AuthFailure cooldown without touching rate_limited.
        tracker.clear_if_auth_failure("bad_auth");
        tracker.clear_if_auth_failure("rate_limited");
        assert_eq!(tracker.cooldown_remaining_secs("bad_auth", now), 0);
        assert!(tracker.cooldown_remaining_secs("rate_limited", now) > 0);
        assert_eq!(
            tracker
                .pick_next_candidate(&accounts, "rate_limited", &tried, now)
                .as_deref(),
            Some("bad_auth")
        );
    }

    #[test]
    fn transport_loss_classifier_matches_process_exit_and_shutdown_only() {
        assert!(is_acp_transport_loss_error(
            "ACP RPC error on session/prompt (code -32099): agy acp process exited unexpectedly"
        ));
        assert!(is_acp_transport_loss_error(
            "ACP RPC error on session/new (code -32000): ACP connection shut down"
        ));
        assert!(is_acp_transport_loss_error(
            "agy acp stdin closed while sending session/prompt"
        ));
        assert!(is_acp_transport_loss_error(
            "ACP RPC channel dropped while awaiting session/prompt"
        ));
        assert!(is_acp_transport_loss_error(
            "ACP prompt worker terminated unexpectedly"
        ));

        // Normal API / client errors must not match, even if stderr mentions broken pipe.
        assert!(!is_acp_transport_loss_error(
            "HTTP 400 INVALID_ARGUMENT\nRecent agy stderr:\nbroken pipe"
        ));
        assert!(!is_acp_transport_loss_error("Aborted"));
        assert!(!is_acp_transport_loss_error(
            "HTTP 429 RESOURCE_EXHAUSTED: quota exceeded"
        ));

        // `error getting token source` classifies as AuthFailure (matching bare inline prefix).
        assert_eq!(
            classify_failover_error("Error getting token source: oauth refresh failed"),
            Some(FailoverReason::AuthFailure)
        );
        assert!(
            classify_inline_acp_error_chunk("Error getting token source: expired")
                .is_some_and(|e| e.reason == FailoverReason::AuthFailure)
        );
    }
}
