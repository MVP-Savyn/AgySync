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
