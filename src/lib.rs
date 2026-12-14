//! Runs Claude Code against any OpenAI-compatible chat completions endpoint.

pub mod anthropic;
pub mod config;
pub mod convert;
pub mod error;
pub mod hedge;
pub mod judge;
pub mod logging;
pub mod openai;
pub mod requestlog;
pub mod response;
pub mod route;
pub mod search;
pub mod server;
pub mod stream;
pub mod text;
pub mod tokens;
pub mod upstream;

use std::future::IntoFuture;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::watch;

/// how long open requests get to finish once shutdown starts
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Serves until `shutdown` resolves, then until open requests finish or `SHUTDOWN_GRACE` runs out.
pub async fn serve(config: config::Config, shutdown: impl Future<Output = ()> + Send + 'static) -> anyhow::Result<()> {
    let listen = config.listen.clone();
    let app = Arc::new(server::App::new(config)?);
    let listener = TcpListener::bind(&listen).await.map_err(|e| anyhow::anyhow!("listening on {listen}: {e}"))?;
    tracing::info!("listening on {}", listener.local_addr()?);
    let (stopping, mut stop) = watch::channel(false);
    let mut grace = stop.clone();
    tokio::spawn(async move {
        shutdown.await;
        let _ = stopping.send(true);
    });
    let server = axum::serve(listener, server::router(app))
        .with_graceful_shutdown(async move {
            let _ = stop.wait_for(|s| *s).await;
        })
        .into_future();
    tokio::select! {
        result = server => result?,
        () = async {
            let _ = grace.wait_for(|s| *s).await;
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        } => tracing::warn!("requests still open {SHUTDOWN_GRACE:?} after shutdown began; closing them"),
    }
    Ok(())
}
