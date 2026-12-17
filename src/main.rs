mod acp;
mod config;
mod ipc;
mod mcp;
mod nano_banana;
mod permissions;
mod runtime;
mod sync;
mod updater;

use crate::acp::client::{AcpBackend, StdioAcpBackend, discover_models};
use crate::config::{PluginConfig, to_omp_model_json};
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
    }
}
