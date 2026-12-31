use crate::config::{atomic_write_str, AppPaths};
use crate::error::{AgySyncError, Result};
use std::fs;
use std::path::Path;

/// Render the official global Antigravity Skill (`~/.gemini/config/skills/agysync/SKILL.md`)
/// allowing the agent to list, upload, download, and check project bundle transfers directly from chat.
pub fn render_agysync_skill_md(cli_binary_path: &Path) -> String {
    let cli_raw = cli_binary_path.to_string_lossy();
    let cli_display = cli_raw.replace(['`', '\r', '\n'], "");
    #[cfg(unix)]
    let cli_cmd = format!("'{}'", cli_display.replace('\'', "'\\''"));
    #[cfg(not(unix))]
    let cli_cmd = format!("\"{}\"", cli_display.replace('"', ""));
    format!(
        r#"---
name: agysync
description: >-
  Manage cross-OS Antigravity memory synchronization and fast project transfers
  (tar + multithreaded zstd bundles via GitHub Private Releases or Gofile).
  Use when the user asks to sync, package, upload, move, transfer, or restore
  projects or Antigravity context between Windows, Linux, and macOS.
---

# `agysync` — Project Transfer & Sync Skill

Use the installed `agysync-cli` binary (`{cli_display}`) with `--json` output to inspect
and control project bundles and memory synchronization safely.

## Core Commands

1. **List discovered projects & remote bundles across OSes:**
   ```bash
   {cli_cmd} projects list --json
   ```
2. **Upload one project or all modified projects (runs streaming multithreaded `tar` + `zstd`):**
   ```bash
   {cli_cmd} bundle push <project_id> --json
   {cli_cmd} bundle push --all --detached --json
   ```
   - Bundles up to **2 GiB** upload as a single asset to GitHub Private Releases.
   - Bundles between **2 GiB and 10 GB** automatically split into **1,900 MiB** parts.
   - Bundles **over 10 GB** require explicit user consent for Gofile; **ALWAYS** warn the user first:
     *"Cualquier persona con el enlace puede descargar estos datos."*
     Only pass `--gofile-consent` after the user explicitly agrees.
3. **Download & restore a project bundle onto this machine:**
   ```bash
   {cli_cmd} bundle pull <project_id> --source-os <windows|linux|macos> --dest "<local_folder>" --json
   ```
   - Preserves OS-specific dependency directories (`node_modules/`, `target/`, `.venv/`).
   - If local files are newer than the bundle, report them to the user before passing `--force --backup`.
   - Automatically saves `project_id <-> local_path` in `config.toml` and rewrites Antigravity memory paths.
4. **Check background upload queue & sync health:**
   ```bash
   {cli_cmd} queue status --json
   {cli_cmd} status --json
   ```
"#
    )
}

/// Atomically install or update `~/.gemini/config/skills/agysync/SKILL.md`.
pub fn install_skill(paths: &AppPaths, cli_binary_path: &Path) -> Result<()> {
    let content = render_agysync_skill_md(cli_binary_path);
    atomic_write_str(&paths.skill_file(), &content)
}

/// Cleanly remove `~/.gemini/config/skills/agysync/SKILL.md` (and the directory only if empty),
/// never following symlinks or deleting unrelated user files.
pub fn uninstall_skill(paths: &AppPaths) -> Result<bool> {
    let dir = paths.skill_dir();
    let Ok(meta) = fs::symlink_metadata(&dir) else {
        return Ok(false);
    };
    if meta.file_type().is_symlink() {
        fs::remove_file(&dir)
            .or_else(|_| fs::remove_dir(&dir))
            .map_err(|e| AgySyncError::io_path(&dir, e))?;
        return Ok(true);
    }
    let skill_file = paths.skill_file();
    let mut removed = false;
    if fs::symlink_metadata(&skill_file).is_ok() {
        fs::remove_file(&skill_file).map_err(|e| AgySyncError::io_path(&skill_file, e))?;
        removed = true;
    }
    if fs::read_dir(&dir)
        .map(|mut d| d.next().is_none())
        .unwrap_or(false)
    {
        let _ = fs::remove_dir(&dir);
    }
    Ok(removed)
}

pub fn is_skill_installed(paths: &AppPaths) -> bool {
    paths.skill_file().is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn installs_valid_frontmatter_skill_and_uninstalls_cleanly() {
        let dir = TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            dir.path().join("home"),
            dir.path().join("home/.gemini"),
            dir.path().join("home/.agysync"),
        );

        install_skill(&paths, Path::new(r"C:\Program Files\agysync\agysync-cli.exe")).unwrap();
        assert!(is_skill_installed(&paths));
        let content = fs::read_to_string(paths.skill_file()).unwrap();
        assert!(content.starts_with("---\nname: agysync\n"));
        assert!(content.contains("Cualquier persona con el enlace"));

        assert!(uninstall_skill(&paths).unwrap());
        assert!(!is_skill_installed(&paths));
    }
}
