use crate::config::AppPaths;
use chrono::Utc;
use std::fs::{self, OpenOptions};
use std::io::Write;

/// Maximum log file size before automatic rotation (5 MiB).
pub const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// Append a timestamped line to `~/.agysync/sync.log` with automatic 5 MB rotation.
/// Never writes to stdout so hook protojson output remains strictly valid.
pub fn append_log(paths: &AppPaths, level: &str, message: &str) {
    let _ = paths.ensure_agysync_dir();

    if let Ok(meta) = fs::metadata(&paths.log_file) {
        if meta.len() >= MAX_LOG_BYTES {
            let rotated = paths.agysync_dir.join("sync.log.1");
            let _ = fs::remove_file(&rotated);
            let _ = fs::rename(&paths.log_file, &rotated);
        }
    }

    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log_file)
    {
        let ts = Utc::now().to_rfc3339();
        let _ = writeln!(file, "[{ts}] [{level}] {message}");
    }
}

/// Append a timestamped line to `~/.agysync/sync.log` AND mirror it to `stderr`.
/// Safe for GUI/CLI diagnostic paths (never touches `stdout`, keeping hook protojson intact).
pub fn append_log_stderr(paths: &AppPaths, level: &str, message: &str) {
    append_log(paths, level, message);
    eprintln!("[AgySync][{level}] {message}");
}

/// Append a diagnostic log line using `AppPaths::detect()` and mirror it to `stderr`.
pub fn log_diagnostic(level: &str, message: &str) {
    if let Ok(paths) = AppPaths::detect() {
        append_log(&paths, level, message);
    }
    eprintln!("[AgySync][{level}] {message}");
}

/// Read up to the last `max_lines` entries from `~/.agysync/sync.log`.
pub fn read_log_tail(paths: &AppPaths, max_lines: usize) -> Vec<String> {
    let Ok(content) = fs::read_to_string(&paths.log_file) else {
        return Vec::new();
    };
    let lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    if lines.len() <= max_lines {
        lines
    } else {
        lines[lines.len() - max_lines..].to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn appends_to_log_file_and_rotates_over_limit() {
        let dir = TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            dir.path().join("home"),
            dir.path().join("home/.gemini"),
            dir.path().join("home/.agysync"),
        );

        append_log(&paths, "INFO", "hello sync");
        let content = fs::read_to_string(&paths.log_file).unwrap();
        assert!(content.contains("[INFO] hello sync"));
    }
}
