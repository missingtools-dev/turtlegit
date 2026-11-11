//! Logging setup: `tracing` to stderr plus a daily-rotated file in the XDG state
//! directory (`~/.local/state/turtlegit/logs/turtlegit.log.<date>`).
//!
//! The level comes from the `TURTLEGIT_LOG` environment variable using
//! `EnvFilter` syntax (e.g. `debug`, `turtlegit_core=trace,info`); default `info`.

use std::path::PathBuf;

use directories::ProjectDirs;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::fmt::writer::MakeWriterExt;
use tracing_subscriber::{fmt, EnvFilter};

/// Environment variable that selects the log filter.
pub const LOG_ENV: &str = "TURTLEGIT_LOG";

/// Keeps the non-blocking file writer alive; drop it at exit to flush.
pub struct LogGuard {
    _file: Option<WorkerGuard>,
}

/// `~/.local/state/turtlegit/logs` (XDG state dir), if a home directory exists.
pub fn log_dir() -> Option<PathBuf> {
    let dirs = ProjectDirs::from("", "", "turtlegit")?;
    let state = dirs.state_dir().unwrap_or_else(|| dirs.data_local_dir());
    Some(state.join("logs"))
}

/// Initialise `tracing` once. Safe to call more than once: later calls do nothing
/// beyond returning an empty guard. Never fails: if the log directory cannot be
/// used, logging goes to stderr only.
pub fn init() -> LogGuard {
    let filter = EnvFilter::try_from_env(LOG_ENV).unwrap_or_else(|_| EnvFilter::new("info"));

    let (file_writer, guard) = match log_dir().filter(|d| std::fs::create_dir_all(d).is_ok()) {
        Some(dir) => {
            let appender = tracing_appender::rolling::daily(dir, "turtlegit.log");
            let (writer, guard) = tracing_appender::non_blocking(appender);
            (Some(writer), Some(guard))
        }
        None => (None, None),
    };

    let builder = fmt().with_env_filter(filter);
    let result = match file_writer {
        Some(file) => builder
            .with_writer(std::io::stderr.and(file))
            .with_ansi(false)
            .try_init(),
        None => builder.with_writer(std::io::stderr).try_init(),
    };
    if result.is_err() {
        // A subscriber was already installed; keep the earlier one.
        return LogGuard { _file: None };
    }
    LogGuard { _file: guard }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_twice_does_not_panic() {
        let _a = init();
        let _b = init();
        tracing::info!("logging test message");
    }

    #[test]
    fn log_dir_ends_with_logs() {
        if let Some(d) = log_dir() {
            assert!(d.ends_with("logs"));
        }
    }
}
