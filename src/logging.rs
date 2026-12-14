use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::time::ChronoLocal;
use tracing_subscriber::prelude::*;

use crate::config::LogConfig;

/// Logs to stderr, and to a daily file under `log.dir` when set. Keep the guard alive, or file lines are lost.
pub fn init(config: &LogConfig) -> anyhow::Result<Option<WorkerGuard>> {
    let filter = || EnvFilter::try_from_env("CLAUDE_PROXY_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let timer = ChronoLocal::new("%Y-%m-%d %H:%M:%S%.3f".into());
    let stderr = tracing_subscriber::fmt::layer().with_writer(std::io::stderr).with_timer(timer.clone()).with_target(false).with_filter(filter());
    let Some(dir) = &config.dir else {
        tracing_subscriber::registry().with(stderr).init();
        return Ok(None);
    };
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("claude-proxy")
        .filename_suffix("log")
        .max_log_files(config.keep_days.max(1))
        .build(dir)?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let file = tracing_subscriber::fmt::layer().with_writer(writer).with_ansi(false).with_timer(timer).with_target(false).with_filter(filter());
    tracing_subscriber::registry().with(stderr).with(file).init();
    Ok(Some(guard))
}
