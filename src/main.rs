mod account_pool;
mod accounts;
mod acp;
mod config;
mod fs_util;
mod ipc;
mod mcp;
mod models;
mod nano_banana;
mod permissions;
mod runtime;
mod session_driver;
mod sync;
mod updater;

use crate::accounts::{
    account_root_dir, ensure_account_home_dir, probe_account_status, probe_account_usage,
    run_cli_login, run_cli_logout, validate_account_id,
};
use crate::acp::client::{AcpBackend, StdioAcpBackend, discover_models};
use crate::config::{PluginConfig, purge_isolated_account_tokens};
use crate::fs_util::remove_dir_all_resilient;
use crate::models::to_omp_model_json;
use crate::nano_banana::{ImageGenRequest, run_nano_banana};
use crate::permissions::{HookGuardMode, evaluate_hook_guard};
use crate::runtime::build_doctor_report_json;
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::io::Read;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "agyrs-omp",
    version,
    about = "Google Antigravity ACP provider & Nano Banana image plugin for Oh-My-Pi (OMP), written in Rust"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run the NDJSON IPC bridge server (used by the OMP plugin shim)
    Serve,
    /// Fast synchronous PreToolUse hook guard for Antigravity ACP (used internally via hooks.json)
    HookGuard {
        /// Guard mode: `bridged` (allow only `omp` MCP server) or `image` (allow only Nano Banana)
        #[arg(long, default_value = "bridged")]
        mode: String,
    },
    /// Probe the local `agy acp` server and print capabilities & health as JSON
    Doctor {
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Discover live models & thinking levels from `agy acp`, update cache, and print JSON
    Models {
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        omp_format: bool,
    },
    /// Generate or edit an image using Antigravity's Nano Banana (`image-generator`)
    Image {
        /// Prompt describing the image to generate or edit
        prompt: String,
        #[arg(short, long)]
        output: Option<String>,
        #[arg(long = "ref")]
        reference_images: Vec<String>,
        #[arg(long)]
        aspect_ratio: Option<String>,
        #[arg(long)]
        style: Option<String>,
    },
    /// Check for or apply updates to `agyrs-omp` from GitHub Releases (or git checkout)
    Update {
        /// Only check if a newer release is available without installing
        #[arg(long)]
        check: bool,
        /// Reinstall even if already on the latest version
        #[arg(long)]
        force: bool,
    },
    /// Manage multiple Antigravity accounts, switching, quota usage, and auto-failover
    Account {
        #[command(subcommand)]
        action: AccountCommand,
    },
}

#[derive(Subcommand, Debug)]
enum AccountCommand {
    /// List configured accounts with live sign-in status (and optional quota usage)
    List {
        /// Also query live `agy usage` quota limits for signed-in accounts
        #[arg(long)]
        usage: bool,
    },
    /// Add a new isolated Antigravity account profile
    Add {
        /// Account profile name (lowercase letters, digits, '-' or '_')
        name: String,
        /// Sign in interactively right after creating the account
        #[arg(long)]
        login: bool,
        /// Use paste-code flow instead of opening a browser (with --login)
        #[arg(long)]
        no_browser: bool,
    },
    /// Switch the active Antigravity account
    Use {
        /// Account profile name
        name: String,
    },
    /// Sign in to an Antigravity account (defaults to active account)
    Login {
        /// Account profile name (defaults to active account)
        name: Option<String>,
        /// Print sign-in URL and paste authorization code instead of opening a browser
        #[arg(long)]
        no_browser: bool,
    },
    /// Sign out of an Antigravity account (defaults to active account)
    Logout {
        /// Account profile name (defaults to active account)
        name: Option<String>,
    },
    /// Remove a non-default isolated account profile and its stored credentials
    Remove {
        /// Account profile name
        name: String,
    },
    /// Enable an account for switching and auto-failover
    Enable {
        /// Account profile name
        name: String,
    },
    /// Disable an account (excluded from auto-failover without deleting credentials)
    Disable {
        /// Account profile name
        name: String,
    },
    /// Show live quota usage from `agy usage` for one or all accounts
    Usage {
        /// Optional account profile name (omit to check all accounts)
        name: Option<String>,
    },
    /// Configure automatic failover on quota/auth errors
    Failover {
        /// Enable or disable auto-failover (on|off|true|false)
        #[arg(long)]
        enabled: Option<bool>,
        /// Default cooldown seconds for a rate-limited account (15..3600)
        #[arg(long)]
        cooldown: Option<u64>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Fast synchronous path for `hook-guard`: skips tokio runtime & tracing init (~1-2ms latency).
    if let Commands::HookGuard { mode } = cli.command {
        let guard_mode = match mode.trim().to_ascii_lowercase().as_str() {
            "image" => HookGuardMode::Image,
            _ => HookGuardMode::Bridged,
        };
        let mut buf = String::new();
        let _ = std::io::stdin().read_to_string(&mut buf);
        let out = evaluate_hook_guard(guard_mode, &buf);
        println!("{}", serde_json::to_string(&out)?);
        return Ok(());
    }

    // Always write logs to stderr — stdout is strictly reserved for NDJSON IPC / JSON output.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_env("AGYRS_OMP_LOG").unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .without_time()
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_async(cli.command))
}

async fn run_async(command: Commands) -> Result<()> {
    let cfg = PluginConfig::load();

    match command {
        Commands::HookGuard { .. } => unreachable!(),
        Commands::Serve => ipc::run_ipc_server(cfg).await,
        Commands::Doctor { cwd } => {
            let cwd = cwd.unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
            });
            let bin = cfg.resolve_agy_bin()?;
            let backend = StdioAcpBackend::connect(&cfg, cfg.guard_profile(), None).await?;
            let cache = discover_models(backend.as_ref(), &cwd).await?;
            let _ = cache.save();
            let report = build_doctor_report_json(
                &bin.display().to_string(),
                backend.init_info(),
                &cache,
                &cfg,
                0,
            );
            backend.shutdown().await;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Commands::Models { cwd, omp_format } => {
            let cwd = cwd.unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
            });
            let backend = StdioAcpBackend::connect(&cfg, cfg.guard_profile(), None).await?;
            let cache = discover_models(backend.as_ref(), &cwd).await?;
            let _ = cache.save();
            backend.shutdown().await;
            if omp_format {
                let omp_models: Vec<_> = cache.models.iter().map(to_omp_model_json).collect();
                println!("{}", serde_json::to_string_pretty(&omp_models)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&cache)?);
            }
            Ok(())
        }
        Commands::Image {
            prompt,
            output,
            reference_images,
            aspect_ratio,
            style,
        } => {
            let req = ImageGenRequest {
                prompt,
                output_path: output,
                reference_images,
                aspect_ratio,
                style,
                cwd: std::env::current_dir().ok().map(|p| p.display().to_string()),
            };
            let res = run_nano_banana(&cfg, &req, None).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }
        Commands::Update { check, force } => {
            if check {
                let res = updater::check_for_update(true).await?;
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                let res = updater::perform_update(force).await?;
                println!("{}", serde_json::to_string_pretty(&res)?);
            }
            Ok(())
        }
        Commands::Account { action } => run_account_cli(cfg, action).await,
    }
}

async fn run_account_cli(mut cfg: PluginConfig, action: AccountCommand) -> Result<()> {
    use serde_json::json;

    match action {
        AccountCommand::List { usage } => {
            let agy_bin = cfg.resolve_agy_bin().ok();
            let mut rows = Vec::with_capacity(cfg.accounts.len());
            let mut probes_to_apply: Vec<(String, crate::accounts::AccountAuthProbe)> = Vec::new();
            let mut changed = false;
            for acct in cfg.accounts.clone() {
                let probe = match &agy_bin {
                    Some(bin) => probe_account_status(bin, &acct).await.ok(),
                    None => None,
                };
                if let Some(p) = &probe {
                    let row_changed = if p.signed_in && p.email.is_some() {
                        acct.email != p.email
                    } else if !p.signed_in {
                        acct.email.is_some() || acct.tier_name.is_some()
                    } else {
                        false
                    };
                    if row_changed {
                        changed = true;
                    }
                    probes_to_apply.push((acct.id.clone(), p.clone()));
                }
                let mut row = json!({
                    "id": acct.id,
                    "active": acct.id == cfg.active_account,
                    "isolatedHome": acct.isolated_home,
                    "disabled": acct.disabled,
                    "email": probe.as_ref().and_then(|p| p.email.clone()).or(acct.email.clone()),
                    "tierName": acct.tier_name,
                    "signedIn": probe.as_ref().map(|p| p.signed_in),
                    "authMethod": probe.as_ref().and_then(|p| p.method.clone()),
                });
                if usage
                    && let Some(bin) = &agy_bin
                    && probe.as_ref().is_none_or(|p| p.signed_in)
                {
                    match probe_account_usage(bin, &acct).await {
                        Ok(entries) => row["usage"] = serde_json::to_value(entries)?,
                        Err(err) => row["usageError"] = json!(format!("{err:#}")),
                    }
                }
                rows.push(row);
            }
            if changed {
                let _ = cfg.update_on_disk(|c| {
                    for (id, p) in &probes_to_apply {
                        if p.signed_in && p.email.is_some() {
                            c.update_account_metadata(id, p.email.clone(), None);
                        } else if !p.signed_in {
                            c.clear_account_metadata(id);
                        }
                    }
                    Ok(())
                });
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "activeAccount": cfg.active_account,
                    "autoFailover": cfg.auto_failover,
                    "failoverCooldownSecs": cfg.failover_cooldown_secs,
                    "accounts": rows,
                }))?
            );
            Ok(())
        }
        AccountCommand::Add {
            name,
            login,
            no_browser,
        } => {
            let profile = cfg.update_on_disk(|c| {
                let profile = c.add_account(&name)?;
                let root = account_root_dir(&profile.id);
                if root.exists() {
                    remove_dir_all_resilient(&root).map_err(|e| {
                        anyhow::anyhow!(
                            "failed to clear leftover directory {} before creating account: {e}",
                            root.display()
                        )
                    })?;
                }
                ensure_account_home_dir(&profile.id)?;
                Ok(profile)
            })?;
            let mut email = None;
            let mut signed_in = false;
            if login {
                let probe = run_cli_login(&cfg, &profile, no_browser).await?;
                signed_in = probe.signed_in;
                email = probe.email.clone();
                if signed_in {
                    cfg.update_on_disk(|c| {
                        c.set_active_account(&profile.id)?;
                        c.update_account_metadata(&profile.id, probe.email, None);
                        Ok(())
                    })?;
                }
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "added": true,
                    "account": profile.id,
                    "activeAccount": cfg.active_account,
                    "isolatedHome": profile.isolated_home,
                    "signedIn": signed_in,
                    "email": email,
                }))?
            );
            Ok(())
        }
        AccountCommand::Use { name } => {
            let (from, target) = cfg.update_on_disk(|c| {
                let prev = c.active_account.clone();
                let target = c.set_active_account(&name)?;
                Ok((prev, target))
            })?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "switched": from != target.id,
                    "from": from,
                    "activeAccount": target.id,
                    "email": target.email,
                }))?
            );
            Ok(())
        }
        AccountCommand::Login { name, no_browser } => {
            let target = match name {
                Some(n) => {
                    let norm = validate_account_id(&n)?;
                    cfg.find_account(&norm)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("Unknown account '{norm}'"))?
                }
                None => cfg.active_account_profile(),
            };
            let probe = run_cli_login(&cfg, &target, no_browser).await?;
            if probe.signed_in && probe.email.is_some() {
                let target_id = target.id.clone();
                let email = probe.email.clone();
                cfg.update_on_disk(|c| {
                    c.update_account_metadata(&target_id, email, None);
                    Ok(())
                })?;
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "account": target.id,
                    "signedIn": probe.signed_in,
                    "email": probe.email,
                    "method": probe.method,
                }))?
            );
            Ok(())
        }
        AccountCommand::Logout { name } => {
            let target = match name {
                Some(n) => {
                    let norm = validate_account_id(&n)?;
                    cfg.find_account(&norm)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("Unknown account '{norm}'"))?
                }
                None => cfg.active_account_profile(),
            };
            run_cli_logout(&cfg, &target).await?;
            if target.isolated_home {
                purge_isolated_account_tokens(&target.id, cfg.app_data_dir.as_deref())?;
            }
            cfg.update_on_disk(|c| {
                c.clear_account_metadata(&target.id);
                Ok(())
            })?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "account": target.id,
                    "loggedOut": true,
                }))?
            );
            Ok(())
        }
        AccountCommand::Remove { name } => {
            let norm = validate_account_id(&name)?;
            if norm == crate::accounts::DEFAULT_ACCOUNT_ID {
                anyhow::bail!(
                    "Cannot remove the built-in '{}' account. You can disable it instead.",
                    crate::accounts::DEFAULT_ACCOUNT_ID
                );
            }
            let target = cfg
                .find_account(&norm)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Unknown account '{norm}'"))?;
            if cfg.accounts.len() <= 1 {
                anyhow::bail!("Cannot remove the last remaining account");
            }
            let mut logout_warning: Option<String> = None;
            if target.isolated_home {
                if let Err(err) = run_cli_logout(&cfg, &target).await {
                    logout_warning = Some(format!("{err:#}"));
                }
                purge_isolated_account_tokens(&target.id, cfg.app_data_dir.as_deref())?;
                let dir = account_root_dir(&target.id);
                if dir.exists() {
                    remove_dir_all_resilient(&dir).map_err(|e| {
                        anyhow::anyhow!(
                            "failed to remove isolated account directory {}: {e}",
                            dir.display()
                        )
                    })?;
                }
            }
            let removed = cfg.update_on_disk(|c| c.remove_account(&target.id))?;
            let mut out = json!({
                "removed": removed.id,
                "activeAccount": cfg.active_account,
            });
            if let Some(warn_msg) = logout_warning {
                out["logoutWarning"] = json!(warn_msg);
            }
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        AccountCommand::Enable { name } => {
            let acct = cfg.update_on_disk(|c| c.set_account_disabled(&name, false))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "account": acct.id,
                    "disabled": acct.disabled,
                    "activeAccount": cfg.active_account,
                }))?
            );
            Ok(())
        }
        AccountCommand::Disable { name } => {
            let acct = cfg.update_on_disk(|c| c.set_account_disabled(&name, true))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "account": acct.id,
                    "disabled": acct.disabled,
                    "activeAccount": cfg.active_account,
                }))?
            );
            Ok(())
        }
        AccountCommand::Usage { name } => {
            let bin = cfg.resolve_agy_bin()?;
            let targets = match name {
                Some(n) => {
                    let norm = validate_account_id(&n)?;
                    let acct = cfg
                        .find_account(&norm)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("Unknown account '{norm}'"))?;
                    vec![acct]
                }
                None => cfg.accounts.clone(),
            };
            let mut rows = Vec::with_capacity(targets.len());
            for acct in targets {
                let status = probe_account_status(&bin, &acct).await.ok();
                let mut row = json!({
                    "id": acct.id,
                    "active": acct.id == cfg.active_account,
                    "email": status.as_ref().and_then(|s| s.email.clone()).or_else(|| acct.email.clone()),
                    "signedIn": status.as_ref().map(|s| s.signed_in),
                });
                match &status {
                    Some(p) if !p.signed_in => row["error"] = json!("not signed in"),
                    _ => match probe_account_usage(&bin, &acct).await {
                        Ok(entries) => row["usage"] = serde_json::to_value(entries)?,
                        Err(err) => row["error"] = json!(format!("{err:#}")),
                    },
                }
                rows.push(row);
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "activeAccount": cfg.active_account,
                    "accounts": rows,
                }))?
            );
            Ok(())
        }
        AccountCommand::Failover { enabled, cooldown } => {
            cfg.update_on_disk(|c| {
                if let Some(en) = enabled {
                    c.auto_failover = en;
                }
                if let Some(secs) = cooldown {
                    c.failover_cooldown_secs = secs.clamp(15, 3600);
                }
                Ok(())
            })?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "autoFailover": cfg.auto_failover,
                    "failoverCooldownSecs": cfg.failover_cooldown_secs,
                }))?
            );
            Ok(())
        }
    }
}
