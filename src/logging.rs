use std::io::Write;
use std::path::PathBuf;

use flexi_logger::{
    detailed_format, style, AdaptiveFormat, Age, Cleanup, Criterion, DeferredNow, Duplicate,
    FileSpec, Logger, LoggerHandle, Naming,
};
use log::Record;

use crate::config::project_dirs;

/// Used when `RUST_LOG` is unset: keeps dependency chatter out of the file.
const DEFAULT_SPEC: &str = "warn,madcommit=info";
/// 5 MiB. The current file also rotates at the first write on a new day.
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Rotated files kept, not days: about a week, less when size rotation kicks in.
const KEEP_ROTATED_FILES: usize = 7;
/// Colored only when stderr is a terminal.
const STDERR_FORMAT: AdaptiveFormat = AdaptiveFormat::Custom(stderr_format, colored_stderr_format);

/// Logs to a rotating file and to stderr.
///
/// The file gets everything passing `RUST_LOG` (default [`DEFAULT_SPEC`]).
/// Stderr gets only errors unless `RUST_LOG` is set, in which case it mirrors
/// the file. If the log file cannot be opened, logging continues on stderr only.
///
/// The returned handle flushes on drop; keep it alive for the whole run.
pub fn init() -> Option<LoggerHandle> {
    let duplicate = if std::env::var_os("RUST_LOG").is_some() {
        Duplicate::All
    } else {
        Duplicate::Error
    };

    let file_logger = log_dir().and_then(|dir| {
        Ok(Logger::try_with_env_or_str(DEFAULT_SPEC)?
            .log_to_file(
                FileSpec::default()
                    .directory(dir)
                    .basename("madcommit")
                    .suppress_timestamp(),
            )
            .rotate(
                Criterion::AgeOrSize(Age::Day, MAX_FILE_BYTES),
                Naming::Timestamps,
                Cleanup::KeepLogFiles(KEEP_ROTATED_FILES),
            )
            .append()
            .format_for_files(detailed_format)
            .duplicate_to_stderr(duplicate)
            .adaptive_format_for_stderr(STDERR_FORMAT)
            .start()?)
    });

    match file_logger {
        Ok(handle) => Some(handle),
        Err(err) => {
            eprintln!("madcommit: file logging disabled: {err}");
            Logger::try_with_env_or_str("error")
                .and_then(|logger| {
                    logger
                        .log_to_stderr()
                        .adaptive_format_for_stderr(STDERR_FORMAT)
                        .start()
                })
                .ok()
        }
    }
}

/// `~/.local/state/madcommit/logs` on Linux; the local data dir elsewhere.
fn log_dir() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let dirs = project_dirs()?;
    let base = dirs.state_dir().unwrap_or_else(|| dirs.data_local_dir());
    Ok(base.join("logs"))
}

/// env_logger's layout: `[2026-12-12T19:44:10+04:00 INFO madcommit] message`.
fn stderr_format(w: &mut dyn Write, now: &mut DeferredNow, record: &Record) -> std::io::Result<()> {
    write!(
        w,
        "[{} {:<5} {}] {}",
        now.format("%Y-%m-%dT%H:%M:%S%:z"),
        record.level(),
        record.module_path().unwrap_or("<unnamed>"),
        record.args()
    )
}

fn colored_stderr_format(
    w: &mut dyn Write,
    now: &mut DeferredNow,
    record: &Record,
) -> std::io::Result<()> {
    let level = record.level();
    write!(
        w,
        "[{} {} {}] {}",
        now.format("%Y-%m-%dT%H:%M:%S%:z"),
        style(level).paint(format!("{level:<5}")),
        record.module_path().unwrap_or("<unnamed>"),
        record.args()
    )
}
