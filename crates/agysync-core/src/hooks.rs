use crate::config::{atomic_write_str, AppPaths};
use crate::error::{AgySyncError, Result};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

pub const HOOK_KEY: &str = "agysync";

/// Build the official Antigravity `hooks.json` entry for `agysync`.
/// Uses flat handler arrays for `SessionStart` and `Stop` as required by Antigravity's hooks contract.
pub fn build_agysync_hook_entry(cli_binary_path: &Path) -> Value {
    let quoted_bin = quote_command_path(cli_binary_path);
    json!({
        "enabled": true,
        "SessionStart": [
            {
                "type": "command",
                "command": format!("{quoted_bin} pull --hook-event session-start --quiet --timeout 10"),
                "timeout": 15
            }
        ],
        "Stop": [
            {
                "type": "command",
                "command": format!("{quoted_bin} hook-stop --quiet"),
                "timeout": 10
            }
        ]
    })
}

/// Non-destructively install or update the `"agysync"` entry inside `~/.gemini/config/hooks.json`,
/// preserving all other user hooks untouched.
pub fn install_hooks(paths: &AppPaths, cli_binary_path: &Path) -> Result<()> {
    let hooks_path = paths.hooks_file();
    let mut root = load_hooks_object(&hooks_path)?;
    root.insert(
        HOOK_KEY.to_string(),
        build_agysync_hook_entry(cli_binary_path),
    );
    let formatted = serde_json::to_string_pretty(&Value::Object(root))?;
    atomic_write_str(&hooks_path, &format!("{formatted}\n"))
}

/// Remove only the `"agysync"` entry from `~/.gemini/config/hooks.json`, preserving all other hooks.
/// Returns `true` if an entry was removed.
pub fn uninstall_hooks(paths: &AppPaths) -> Result<bool> {
    let hooks_path = paths.hooks_file();
    if !hooks_path.exists() {
        return Ok(false);
    }

    let mut root = load_hooks_object(&hooks_path)?;
    let removed = root.remove(HOOK_KEY).is_some();
    if removed {
        let formatted = serde_json::to_string_pretty(&Value::Object(root))?;
        atomic_write_str(&hooks_path, &format!("{formatted}\n"))?;
    }
    Ok(removed)
}

/// Check whether `"agysync"` hook entry is currently present and enabled in `hooks.json`.
pub fn are_hooks_installed(paths: &AppPaths) -> Result<bool> {
    let hooks_path = paths.hooks_file();
    if !hooks_path.exists() {
        return Ok(false);
    }
    let root = load_hooks_object(&hooks_path)?;
    let Some(entry) = root.get(HOOK_KEY) else {
        return Ok(false);
    };
    let enabled = entry
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let has_start = entry
        .get("SessionStart")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    let has_stop = entry
        .get("Stop")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    Ok(enabled && has_start && has_stop)
}

fn load_hooks_object(hooks_path: &Path) -> Result<Map<String, Value>> {
    if !hooks_path.exists() {
        return Ok(Map::new());
    }
    let raw = fs::read_to_string(hooks_path).map_err(|e| AgySyncError::io_path(hooks_path, e))?;
    let clean = raw.trim_start_matches('\u{FEFF}').trim();
    if clean.is_empty() {
        return Ok(Map::new());
    }
    let val: Value = serde_json::from_str(clean).map_err(|e| {
        AgySyncError::Hook(format!(
            "Existing hooks.json at {} is invalid JSON: {e}",
            hooks_path.display()
        ))
    })?;
    val.as_object().cloned().ok_or_else(|| {
        AgySyncError::Hook(format!(
            "Existing hooks.json at {} must be a top-level JSON object",
            hooks_path.display()
        ))
    })
}

fn quote_command_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    #[cfg(unix)]
    {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
    #[cfg(not(unix))]
    {
        // Windows `cmd.exe` does not interpret `\"` as an escaped quote and expands `%VAR%`.
        let sanitized = s.replace(['"', '\r', '\n'], "");
        format!("\"{sanitized}\"")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn install_and_uninstall_preserve_existing_user_hooks() {
        let dir = TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            dir.path().join("home"),
            dir.path().join("home/.gemini"),
            dir.path().join("home/.agysync"),
        );

        let existing = json!({
            "my-linter": {
                "PostToolUse": [
                    {
                        "matcher": "run_command",
                        "hooks": [{ "type": "command", "command": "./lint.sh" }]
                    }
                ]
            }
        });
        atomic_write_str(
            &paths.hooks_file(),
            &serde_json::to_string_pretty(&existing).unwrap(),
        )
        .unwrap();

        let bin = Path::new(r"C:\Program Files\agysync\agysync-cli.exe");
        install_hooks(&paths, bin).unwrap();
        assert!(are_hooks_installed(&paths).unwrap());

        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(paths.hooks_file()).unwrap()).unwrap();
        assert!(parsed.get("my-linter").is_some());
        assert!(parsed["agysync"]["SessionStart"].is_array());
        assert!(parsed["agysync"]["Stop"].is_array());
        assert!(parsed["agysync"]["SessionStart"][0]["command"]
            .as_str()
            .unwrap()
            .contains("--hook-event session-start"));

        assert!(uninstall_hooks(&paths).unwrap());
        assert!(!are_hooks_installed(&paths).unwrap());
        let after: Value =
            serde_json::from_str(&fs::read_to_string(paths.hooks_file()).unwrap()).unwrap();
        assert!(after.get("agysync").is_none());
        assert!(after.get("my-linter").is_some());
    }
}
