use std::path::Path;

use anyhow::Result;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;

/// Initialise tracing to stderr + a rolling log file.
///
/// Mirrors the Java log behaviour fixed in v1.53.4: files roll over and older
/// files are kept (`max_log_files`, default 30). The directory must already exist.
pub fn init(log_dir: &Path, max_log_files: usize) -> Result<WorkerGuard> {
    let file_appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("jmedia")
        .filename_suffix("log")
        .max_log_files(max_log_files)
        .build(log_dir)
        .map_err(|e| anyhow::anyhow!("failed to build rolling log appender: {e}"))?;

    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,jmedia_server=debug,jmedia_db=debug"));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(non_blocking)
        .init();

    Ok(guard)
}
