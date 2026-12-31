use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use desktray::api;
use desktray::config::AppConfig;
use desktray::engine::DeskTrayEngine;
use desktray::mcp;
use desktray::models::{ActionKind, ActionRequest, SafetyMode};
use desktray::storage::Storage;

#[derive(Parser)]
#[command(
    name = "desktray",
    version,
    about = "100% local tray-only Windows UI Automation & raw Chrome CDP actuation daemon with native MCP & APIs"
)]
struct Cli {
    /// Path to a custom TOML config file.
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the DeskTray HTTP/WS/SSE/MCP daemon (and tray icon when built with `--features tray`).
    Run {
        /// Run headless without a system tray icon.
        #[arg(long)]
        headless: bool,
        /// Override listening port (default: 4831).
        #[arg(long)]
        port: Option<u16>,
        /// Override safety mode (observe, confirm, execute).
        #[arg(long)]
        mode: Option<SafetyMode>,
    },
    /// Run the native MCP server over stdio (standalone, or bridge to a running daemon with --bridge).
    Mcp {
        /// Proxy stdio JSON-RPC requests to a running DeskTray HTTP daemon.
        #[arg(long)]
        bridge: bool,
    },
    /// Print daemon status from a running DeskTray instance.
    Status,
    /// List visible top-level windows.
    Windows,
    /// Capture a compact @e ref-indexed UIA3 action graph for the foreground or specified window.
    Tree {
        #[arg(long)]
        window_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Execute a quick action (open app, open URL, click ref, type text).
    Act {
        action: ActionKind,
        #[arg(long)]
        r#ref: Option<String>,
        #[arg(long)]
        app: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Trigger the kill switch on a running daemon.
    Abort,
    /// Clear the kill-switch halt state on a running daemon.
    Reset,
    /// Configuration helpers.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Write a starter config.toml to the default or provided path.
    Init {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Print the active configuration path.
    Path,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let mut cfg = AppConfig::load(cli.config.as_deref())?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    match cli.command.unwrap_or(Commands::Run {
        headless: false,
        port: None,
        mode: None,
    }) {
        Commands::Run {
            headless,
            port,
            mode,
        } => {
            if let Some(p) = port {
                cfg.server.port = p;
            }
            if let Some(m) = mode {
                cfg.policy.mode = m;
            }
            let storage = Storage::open(&cfg.resolved_db_path())?;
            let engine = DeskTrayEngine::new(cfg.clone(), storage)?;

            #[cfg(windows)]
            {
                let eng = engine.clone();
                let shutdown = tokio_util::sync::CancellationToken::new();
                desktray::platform::windows::spawn_kill_switch_listener(
                    &cfg.backend.kill_switch_hotkey,
                    move |reason| {
                        let e = eng.clone();
                        tokio::spawn(async move {
                            e.trigger_kill_switch(reason).await;
                        });
                    },
                    shutdown,
                );
            }

            let bind_addr = format!("{}:{}", cfg.server.host, cfg.server.port);
            let server_engine = engine.clone();
            let server_handle = rt.spawn(async move {
                api::spawn_webhook_dispatcher(server_engine.clone());
                let app = api::build_router(server_engine);
                let listener = TcpListener::bind(&bind_addr).await?;
                tracing::info!("DeskTray daemon listening on http://{bind_addr}");
                tracing::info!("MCP endpoint ready at http://{bind_addr}/mcp");
                axum::serve(listener, app).await?;
                Ok::<(), anyhow::Error>(())
            });

            #[cfg(feature = "tray")]
            if !headless {
                return desktray::tray::run_tray_loop(engine, rt.handle().clone());
            }

            let _ = headless;
            rt.block_on(async move {
                tokio::select! {
                    res = server_handle => res??,
                    _ = tokio::signal::ctrl_c() => {
                        tracing::info!("DeskTray shutting down on Ctrl+C");
                    }
                }
                Ok::<(), anyhow::Error>(())
            })
        }
        Commands::Mcp { bridge } => rt.block_on(async move {
            if bridge {
                mcp::run_stdio_bridge(&cfg.base_url(), cfg.server.auth_token.as_deref()).await
            } else {
                let storage = Storage::open(&cfg.resolved_db_path())?;
                let engine = DeskTrayEngine::new(cfg, storage)?;
                mcp::run_stdio_standalone(engine).await
            }
        }),
        Commands::Status => rt.block_on(async move {
            let url = format!("{}/api/v1/status", cfg.base_url());
            let client = reqwest::Client::new();
            let mut req = client.get(url);
            if let Some(ref tok) = cfg.server.auth_token {
                req = req.bearer_auth(tok);
            }
            let body = req.send().await?.text().await?;
            println!("{body}");
            Ok(())
        }),
        Commands::Windows => rt.block_on(async move {
            let storage = Storage::open_in_memory()?;
            let engine = DeskTrayEngine::new(cfg, storage)?;
            let wins = engine.list_windows().await?;
            println!("{}", serde_json::to_string_pretty(&wins)?);
            Ok(())
        }),
        Commands::Tree { window_id, json } => rt.block_on(async move {
            let storage = Storage::open_in_memory()?;
            let engine = DeskTrayEngine::new(cfg, storage)?;
            let snap = engine.snapshot_desktop(window_id.as_deref()).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&snap)?);
            } else {
                print!("{}", snap.to_compact_text());
            }
            Ok(())
        }),
        Commands::Act {
            action,
            r#ref,
            app,
            url,
            text,
            dry_run,
        } => rt.block_on(async move {
            let storage = Storage::open(&cfg.resolved_db_path())?;
            let engine = DeskTrayEngine::new(cfg, storage)?;
            let req = ActionRequest {
                action,
                target_ref: r#ref,
                window_id: None,
                tab_id: None,
                text,
                app,
                url,
                args: vec![],
                x: None,
                y: None,
                delta_y: None,
                dry_run,
                reason: Some("cli".into()),
                skip_verify: false,
                approved_id: None,
            };
            let res = engine.execute(req).await;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }),
        Commands::Abort => rt.block_on(async move {
            let url = format!("{}/api/v1/abort", cfg.base_url());
            let body = reqwest::Client::new().post(url).send().await?.text().await?;
            println!("{body}");
            Ok(())
        }),
        Commands::Reset => rt.block_on(async move {
            let url = format!("{}/api/v1/reset", cfg.base_url());
            let body = reqwest::Client::new().post(url).send().await?.text().await?;
            println!("{body}");
            Ok(())
        }),
        Commands::Config { action } => match action {
            ConfigAction::Init { path } => {
                let target = path.unwrap_or_else(AppConfig::default_config_path);
                AppConfig::write_example(&target)?;
                println!("Wrote config to {}", target.display());
                Ok(())
            }
            ConfigAction::Path => {
                println!("{}", AppConfig::default_config_path().display());
                Ok(())
            }
        },
    }
}
