use std::path::PathBuf;

use clap::{Parser, Subcommand};

use claude_proxy::config::Config;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// config file
    #[arg(short, long, env = "CLAUDE_PROXY_CONFIG", default_value = "claude-proxy.toml", global = true)]
    config: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// serve in the foreground (the default)
    Serve,
    /// check the config and exit
    Check,
    /// install as a Windows service that runs with this config
    #[cfg(windows)]
    InstallService,
    /// remove the Windows service
    #[cfg(windows)]
    UninstallService,
    /// run under the Windows service manager (used by the installed service)
    #[cfg(windows)]
    #[command(hide = true)]
    RunService,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let config_path = std::path::absolute(&cli.config)?;
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            let config = Config::load(&config_path)?;
            let _guard = claude_proxy::logging::init(&config.log)?;
            tokio::runtime::Runtime::new()?.block_on(claude_proxy::serve(config, shutdown_signal()))
        }
        Command::Check => {
            let config = Config::load(&config_path)?;
            println!("{}: ok, upstream {}, listening on {}", config_path.display(), config.upstream.base_url, config.listen);
            Ok(())
        }
        #[cfg(windows)]
        Command::InstallService => service::install(&config_path),
        #[cfg(windows)]
        Command::UninstallService => service::uninstall(),
        #[cfg(windows)]
        Command::RunService => service::run(config_path),
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    tracing::info!("shutting down");
}

#[cfg(windows)]
mod service;
