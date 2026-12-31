use crate::bundler::chunker::{ChunkedArchive, StreamingChunkWriter, VerifiedChunkReader};
use crate::error::{AgySyncError, Result};
use crate::projects::discovery::DEFAULT_EXCLUDED_PROJECT_DIRS;
use ignore::WalkBuilder;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use tar::{Archive, Builder};

/// Compute recommended Zstd worker threads: `max(1, num_cpus - 1)` so system stays responsive.
pub fn recommended_zstd_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1).max(1) as u32)
        .unwrap_or(1)
}

#[derive(Debug, Clone)]
pub struct ArchiveOptions {
    pub chunk_size_bytes: u64,
    pub zstd_level: i32,
    pub zstd_threads: u32,
    pub extra_excludes: Vec<String>,
}

impl Default for ArchiveOptions {
    fn default() -> Self {
        Self {
            chunk_size_bytes: 1_900 * 1024 * 1024,
            zstd_level: 3, // Fast high-ratio default ideal for multi-core zstd
            zstd_threads: recommended_zstd_threads(),
            extra_excludes: Vec::new(),
        }
    }
}

/// Stream-compress `project_root` into `.tar.zst` (splitting into `chunk_size_bytes` parts if larger)
/// using multithreaded Zstd and `ignore`-based filtering.
/// Preserves `.git/` and `.env*` while excluding OS-specific compiled/regenerable directories.
pub fn archive_project_streaming<F>(
    project_root: &Path,
    output_dir: &Path,
    project_slug: &str,
    options: &ArchiveOptions,
    mut on_progress: F,
) -> Result<ChunkedArchive>
where
    F: FnMut(u64),
{
    if !project_root.is_dir() {
        return Err(AgySyncError::Transfer(format!(
            "Project directory does not exist: {}",
            project_root.display()
        )));
    }

    let safe_slug = sanitize_filename_slug(project_slug);
    let base_name = format!("{safe_slug}.tar.zst");

    let chunk_writer =
        StreamingChunkWriter::new(output_dir, &base_name, options.chunk_size_bytes)?;

    let mut encoder = zstd::stream::write::Encoder::new(chunk_writer, options.zstd_level)
        .map_err(|e| AgySyncError::Transfer(format!("Failed to initialize zstd encoder: {e}")))?;

    if options.zstd_threads > 1 {
        // Best-effort multithreading (requires zstdmt feature; falls back cleanly if unavailable)
        let _ = encoder.multithread(options.zstd_threads);
    }

    let mut tar_builder = Builder::new(encoder);
    tar_builder.follow_symlinks(false);

    let extra_set: BTreeSet<String> = options
        .extra_excludes
        .iter()
        .map(|s| s.trim_matches(['/', '\\']).to_ascii_lowercase())
        .collect();

    let walker = WalkBuilder::new(project_root)
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            // Always preserve `.git` and `.env*` files.
            if name == ".git" || name.starts_with(".env") {
                return true;
            }
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                if DEFAULT_EXCLUDED_PROJECT_DIRS
                    .iter()
                    .any(|ex| ex.eq_ignore_ascii_case(&name))
                {
                    return false;
                }
                if extra_set.contains(&name.to_ascii_lowercase()) {
                    return false;
                }
            }
            true
        })
        .build();

    let mut processed_bytes = 0u64;
    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        let rel = match path.strip_prefix(project_root) {
            Ok(r) => r,
            Err(_) => continue,
        };

        let ft = match entry.file_type() {
            Some(ft) => ft,
            None => continue,
        };

        if ft.is_dir() {
            tar_builder
                .append_dir(rel, path)
                .map_err(|e| AgySyncError::Transfer(format!("tar append_dir {}: {e}", rel.display())))?;
        } else if ft.is_file() {
            let file_len = entry.metadata().map(|m| m.len()).unwrap_or(0);
            tar_builder
                .append_path_with_name(path, rel)
                .map_err(|e| AgySyncError::Transfer(format!("tar append_file {}: {e}", rel.display())))?;
            processed_bytes = processed_bytes.saturating_add(file_len);
            on_progress(processed_bytes);
        }
    }

    let encoder = tar_builder
        .into_inner()
        .map_err(|e| AgySyncError::Transfer(format!("Failed to finalize tar stream: {e}")))?;
    let chunk_writer = encoder
        .finish()
        .map_err(|e| AgySyncError::Transfer(format!("Failed to finish zstd stream: {e}")))?;
    chunk_writer.finish()
}

const MAX_EXTRACTED_ENTRIES: usize = 500_000;
const MAX_EXTRACTED_BYTES: u64 = 50 * 1024 * 1024 * 1024; // 50 GiB bomb guard

/// Stream-decompress and verify chunked `.tar.zst` parts directly into `dest_dir`,
/// guarding against ZipSlip / path-traversal entries and decompression bombs.
pub fn decompress_chunks_to_dir(
    parts: Vec<(PathBuf, Option<String>)>,
    expected_archive_sha256: Option<String>,
    dest_dir: &Path,
) -> Result<usize> {
    fs::create_dir_all(dest_dir).map_err(|e| AgySyncError::io_path(dest_dir, e))?;

    let mut reader = VerifiedChunkReader::new(parts, expected_archive_sha256);
    let decoder = zstd::stream::read::Decoder::new(&mut reader)
        .map_err(|e| AgySyncError::Transfer(format!("Failed to initialize zstd decoder: {e}")))?;
    let mut archive = Archive::new(decoder);

    let mut extracted_files = 0usize;
    let mut extracted_bytes = 0u64;
    let entries = archive
        .entries()
        .map_err(|e| AgySyncError::Transfer(format!("Failed to read tar entries: {e}")))?;

    for entry_res in entries {
        let mut entry =
            entry_res.map_err(|e| AgySyncError::Transfer(format!("Corrupt tar entry: {e}")))?;
        let rel = entry
            .path()
            .map_err(|e| AgySyncError::Transfer(format!("Invalid tar entry path: {e}")))?
            .into_owned();

        validate_safe_relative_path(&rel)?;

        extracted_files += 1;
        if extracted_files > MAX_EXTRACTED_ENTRIES {
            return Err(AgySyncError::Transfer(
                "Archive exceeded maximum allowed entry count".to_string(),
            ));
        }

        let entry_size = entry.header().size().unwrap_or(0);
        extracted_bytes = extracted_bytes.saturating_add(entry_size);
        if extracted_bytes > MAX_EXTRACTED_BYTES {
            return Err(AgySyncError::Transfer(
                "Archive exceeded maximum allowed extracted size".to_string(),
            ));
        }

        let out_path = dest_dir.join(&rel);
        if entry.header().entry_type().is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| AgySyncError::io_path(&out_path, e))?;
        } else if entry.header().entry_type().is_file() {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| AgySyncError::io_path(parent, e))?;
            }
            entry
                .unpack(&out_path)
                .map_err(|e| AgySyncError::Transfer(format!("Failed to unpack {}: {e}", rel.display())))?;
        }
    }

    // Drain any trailing bytes from underlying VerifiedChunkReader so global SHA-256 is always verified!
    let mut drain_buf = [0u8; 8192];
    while reader
        .read(&mut drain_buf)
        .map_err(|e| AgySyncError::Transfer(format!("Archive integrity check failed: {e}")))?
        > 0
    {}

    Ok(extracted_files)
}

fn validate_safe_relative_path(path: &Path) -> Result<()> {
    for comp in path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AgySyncError::Transfer(format!(
                    "Unsafe path inside archive rejected: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn sanitize_filename_slug(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "project".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::atomic_write_str;
    use std::time::Instant;
    use tempfile::TempDir;

    #[test]
    fn multithreaded_streaming_archive_chunk_and_restore_bit_for_bit() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("sample_project");
        let out_chunks = tmp.path().join("chunks");
        let restored = tmp.path().join("restored");

        // Create realistic project files: .git, .env, source code, and large semi-random binary data
        // plus excluded node_modules & target directories.
        atomic_write_str(&src.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        atomic_write_str(&src.join(".env.local"), "API_URL=http://localhost:3000\n").unwrap();
        atomic_write_str(&src.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
        atomic_write_str(&src.join("node_modules/pkg/index.js"), "console.log('skip');\n").unwrap();
        atomic_write_str(&src.join("target/debug/app.exe"), "binary_skip").unwrap();

        // Create ~6 MB of incompressible-ish data so compressed output exceeds 2 MB chunk limit
        let mut lcg: u64 = 0x1234_5678_9abc_def0;
        let mut pseudo_random = vec![0u8; 5 * 1024 * 1024];
        for b in &mut pseudo_random {
            lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (lcg >> 33) as u8;
        }
        fs::create_dir_all(src.join("assets")).unwrap();
        fs::write(src.join("assets/weights.bin"), &pseudo_random).unwrap();

        let opts = ArchiveOptions {
            chunk_size_bytes: 2 * 1024 * 1024, // 2 MiB limit for test partitioning
            zstd_level: 3,
            zstd_threads: recommended_zstd_threads(),
            extra_excludes: Vec::new(),
        };

        let start = Instant::now();
        let mut last_progress = 0u64;
        let archive = archive_project_streaming(&src, &out_chunks, "Sample Project", &opts, |p| {
            last_progress = p;
        })
        .unwrap();
        let elapsed = start.elapsed();

        assert!(last_progress >= pseudo_random.len() as u64);
        assert!(
            archive.parts.len() >= 2,
            "expected >= 2 chunks at 2 MiB limit, got {}",
            archive.parts.len()
        );
        assert!(elapsed.as_secs() < 15, "multithreaded zstd took too long: {elapsed:?}");

        // Reassemble & decompress with full SHA-256 verification
        let reader_parts = archive
            .parts
            .iter()
            .map(|p| (p.path.clone(), Some(p.sha256.clone())))
            .collect();
        let count =
            decompress_chunks_to_dir(reader_parts, Some(archive.archive_sha256.clone()), &restored)
                .unwrap();
        assert!(count >= 4);

        // Verify .git, .env.local, src/lib.rs, and binary payload bit-for-bit
        assert_eq!(
            fs::read_to_string(restored.join(".git/HEAD")).unwrap(),
            "ref: refs/heads/main\n"
        );
        assert_eq!(
            fs::read_to_string(restored.join(".env.local")).unwrap(),
            "API_URL=http://localhost:3000\n"
        );
        assert_eq!(fs::read(restored.join("assets/weights.bin")).unwrap(), pseudo_random);

        // Verify excluded OS build dirs were NOT packaged
        assert!(!restored.join("node_modules").exists());
        assert!(!restored.join("target").exists());
    }
}
