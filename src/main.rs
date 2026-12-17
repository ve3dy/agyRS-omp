mod acp;
mod config;
mod ipc;
mod mcp;
mod nano_banana;
mod permissions;
mod runtime;

use crate::acp::client::AcpClient;
use crate::config::{PluginConfig, to_omp_model_json};
use crate::nano_banana::{ImageGenRequest, run_nano_banana};
use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::json;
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
}

#[tokio::main]
async fn main() -> Result<()> {
    // Always write logs to stderr — stdout is strictly reserved for NDJSON IPC / JSON output.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_env("AGYRS_OMP_LOG").unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .without_time()
        .init();

    let cli = Cli::parse();
    let cfg = PluginConfig::load();

    match cli.command {
        Commands::Serve => ipc::run_ipc_server(cfg).await,
        Commands::Doctor { cwd } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let bin = cfg.resolve_agy_bin()?;
            let client = AcpClient::connect(&cfg, None).await?;
            let cache = client.discover_models(&cwd).await?;
            let _ = cache.save();
            let report = json!({
                "ok": true,
                "agyBin": bin.display().to_string(),
                "protocolVersion": client.init.protocol_version,
                "agentInfo": client.init.agent_info,
                "authMethods": client.init.auth_methods,
                "tierName": cache.tier_name,
                "modelsCount": cache.models.len(),
                "models": cache.models,
                "toolMode": cfg.tool_mode,
                "permissionMode": cfg.permission_mode,
                "nanoBanana": {
                    "available": true,
                    "dispatcherModel": cfg.image_model
                }
            });
            client.shutdown().await;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Commands::Models { cwd, omp_format } => {
            let cwd = cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let client = AcpClient::connect(&cfg, None).await?;
            let cache = client.discover_models(&cwd).await?;
            let _ = cache.save();
            client.shutdown().await;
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
            let res = run_nano_banana(&cfg, &req).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }
    }
}
