use crate::error::{AgySyncError, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;

/// Metadata for a single produced chunk file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkArtifact {
    pub index: usize,
    pub filename: String,
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
}

/// Completed streaming archive split into 1 or more SHA-256 verified chunk files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkedArchive {
    pub parts: Vec<ChunkArtifact>,
    pub total_size_bytes: u64,
    pub archive_sha256: String,
}

/// Streaming writer that splits an incoming byte stream into fixed-size chunk files
/// (`chunk_size_bytes`, default 1,900 MiB) while computing per-part AND global SHA-256 on the fly
/// with O(1) bounded memory usage.
pub struct StreamingChunkWriter {
    output_dir: PathBuf,
    base_filename: String,
    chunk_size_bytes: u64,
    current_index: usize,
    current_path: Option<PathBuf>,
    current_writer: Option<BufWriter<File>>,
    current_bytes: u64,
    part_hasher: Sha256,
    global_hasher: Sha256,
    total_bytes: u64,
    finished_parts: Vec<ChunkArtifact>,
}

impl StreamingChunkWriter {
    pub fn new(
        output_dir: impl Into<PathBuf>,
        base_filename: impl Into<String>,
        chunk_size_bytes: u64,
    ) -> Result<Self> {
        if chunk_size_bytes == 0 {
            return Err(AgySyncError::Config(
                "chunk_size_bytes must be greater than zero".to_string(),
            ));
        }
        let output_dir = output_dir.into();
        fs::create_dir_all(&output_dir).map_err(|e| AgySyncError::io_path(&output_dir, e))?;

        Ok(Self {
            output_dir,
            base_filename: base_filename.into(),
            chunk_size_bytes,
            current_index: 0,
            current_writer: None,
            current_path: None,
            current_bytes: 0,
            part_hasher: Sha256::new(),
            global_hasher: Sha256::new(),
            total_bytes: 0,
            finished_parts: Vec::new(),
        })
    }

    pub fn total_bytes_written(&self) -> u64 {
        self.total_bytes
    }

    fn open_next_part(&mut self) -> io::Result<()> {
        self.current_index += 1;
        let filename = format!("{}.part{:03}", self.base_filename, self.current_index);
        let path = self.output_dir.join(&filename);
        let file = File::create(&path)?;
        self.current_writer = Some(BufWriter::with_capacity(256 * 1024, file));
        self.current_path = Some(path);
        self.current_bytes = 0;
        self.part_hasher = Sha256::new();
        Ok(())
    }

    fn finalize_current_part(&mut self) -> io::Result<()> {
        if let Some(mut writer) = self.current_writer.take() {
            writer.flush()?;
            let path = self.current_path.take().expect("current_path set");
            let filename = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let sha256 = hex::encode(self.part_hasher.finalize_reset());
            self.finished_parts.push(ChunkArtifact {
                index: self.current_index,
                filename,
                path,
                size: self.current_bytes,
                sha256,
            });
            self.current_bytes = 0;
        }
        Ok(())
    }

    /// Flush the final part and return the complete `ChunkedArchive`.
    /// If the entire stream fit in a single part, renames `.part001` cleanly to `<base_filename>`.
    pub fn finish(mut self) -> Result<ChunkedArchive> {
        self.finalize_current_part()?;

        // Rename single-part archive cleanly to `<base_filename>` (no `.part001` suffix).
        if self.finished_parts.len() == 1 {
            let only = &mut self.finished_parts[0];
            let clean_path = self.output_dir.join(&self.base_filename);
            if only.path != clean_path {
                if let Err(err) = fs::rename(&only.path, &clean_path) {
                    if clean_path.exists() {
                        let _ = fs::remove_file(&clean_path);
                        fs::rename(&only.path, &clean_path)
                            .map_err(|e| AgySyncError::io_path(&clean_path, e))?;
                    } else {
                        return Err(AgySyncError::io_path(&clean_path, err));
                    }
                }
                only.path = clean_path;
                only.filename = self.base_filename.clone();
            }
        }

        let archive_sha256 = hex::encode(self.global_hasher.finalize());
        Ok(ChunkedArchive {
            parts: self.finished_parts,
            total_size_bytes: self.total_bytes,
            archive_sha256,
        })
    }
}

impl Write for StreamingChunkWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut offset = 0;
        while offset < buf.len() {
            if self.current_writer.is_none() {
                self.open_next_part()?;
            }
            let remaining_in_part = (self.chunk_size_bytes - self.current_bytes) as usize;
            if remaining_in_part == 0 {
                self.finalize_current_part()?;
                self.open_next_part()?;
                continue;
            }

            let to_write = (buf.len() - offset).min(remaining_in_part);
            let slice = &buf[offset..offset + to_write];

            if let Some(writer) = self.current_writer.as_mut() {
                writer.write_all(slice)?;
            }
            self.part_hasher.update(slice);
            self.global_hasher.update(slice);
            self.current_bytes += to_write as u64;
            self.total_bytes += to_write as u64;
            offset += to_write;

            if self.current_bytes >= self.chunk_size_bytes {
                self.finalize_current_part()?;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(writer) = self.current_writer.as_mut() {
            writer.flush()?;
        }
        Ok(())
    }
}

/// Sequential streaming reader over 1..N chunk files that verifies both per-part SHA-256
/// and overall archive SHA-256 on the fly without loading full archives into memory.
pub struct VerifiedChunkReader {
    parts: Vec<(PathBuf, Option<String>)>,
    expected_archive_sha256: Option<String>,
    cursor: usize,
    current_reader: Option<BufReader<File>>,
    part_hasher: Sha256,
    global_hasher: Sha256,
    verified_global: bool,
}

impl VerifiedChunkReader {
    pub fn new(
        parts: Vec<(PathBuf, Option<String>)>,
        expected_archive_sha256: Option<String>,
    ) -> Self {
        Self {
            parts,
            expected_archive_sha256,
            cursor: 0,
            current_reader: None,
            part_hasher: Sha256::new(),
            global_hasher: Sha256::new(),
            verified_global: false,
        }
    }

    fn open_current(&mut self) -> io::Result<bool> {
        if self.cursor >= self.parts.len() {
            return Ok(false);
        }
        let path = &self.parts[self.cursor].0;
        let file = File::open(path)?;
        self.current_reader = Some(BufReader::with_capacity(256 * 1024, file));
        self.part_hasher = Sha256::new();
        Ok(true)
    }
}

impl Read for VerifiedChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.current_reader.is_none() && !self.open_current()? {
                if !self.verified_global {
                    self.verified_global = true;
                    let actual_global = hex::encode(self.global_hasher.finalize_reset());
                    if let Some(expected) = &self.expected_archive_sha256 {
                        if !actual_global.eq_ignore_ascii_case(expected) {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "Archive SHA-256 mismatch: expected {expected}, got {actual_global}"
                                ),
                            ));
                        }
                    }
                }
                return Ok(0);
            }

            let n = self.current_reader.as_mut().unwrap().read(buf)?;
            if n > 0 {
                self.part_hasher.update(&buf[..n]);
                self.global_hasher.update(&buf[..n]);
                return Ok(n);
            }

            // Reached EOF of current part -> verify per-part SHA-256 before moving to next part.
            let actual_part = hex::encode(self.part_hasher.finalize_reset());
            if let Some(expected_part) = &self.parts[self.cursor].1 {
                if !actual_part.eq_ignore_ascii_case(expected_part) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "Part {} SHA-256 mismatch: expected {expected_part}, got {actual_part}",
                            self.cursor + 1
                        ),
                    ));
                }
            }
            self.current_reader = None;
            self.cursor += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn splits_and_reassembles_with_sha256_integrity_verification() {
        let dir = TempDir::new().unwrap();
        let payload: Vec<u8> = (0..(5 * 1024 * 1024 + 123))
            .map(|i| ((i * 31) % 251) as u8)
            .collect();

        // Split into 2 MiB chunks -> 3 parts
        let mut writer =
            StreamingChunkWriter::new(dir.path(), "demo.tar.zst", 2 * 1024 * 1024).unwrap();
        writer.write_all(&payload).unwrap();
        let archive = writer.finish().unwrap();

        assert_eq!(archive.parts.len(), 3);
        assert_eq!(archive.parts[0].filename, "demo.tar.zst.part001");
        assert_eq!(archive.parts[1].filename, "demo.tar.zst.part002");
        assert_eq!(archive.parts[2].filename, "demo.tar.zst.part003");
        assert_eq!(archive.total_size_bytes, payload.len() as u64);

        let reader_parts = archive
            .parts
            .iter()
            .map(|p| (p.path.clone(), Some(p.sha256.clone())))
            .collect();
        let mut reader = VerifiedChunkReader::new(reader_parts, Some(archive.archive_sha256.clone()));
        let mut restored = Vec::new();
        reader.read_to_end(&mut restored).unwrap();
        assert_eq!(restored, payload);

        // Corrupt 1 byte in part 2 -> MUST fail integrity check!
        let mut corrupted = fs::read(&archive.parts[1].path).unwrap();
        corrupted[10] ^= 0xFF;
        fs::write(&archive.parts[1].path, corrupted).unwrap();

        let bad_parts = archive
            .parts
            .iter()
            .map(|p| (p.path.clone(), Some(p.sha256.clone())))
            .collect();
        let mut bad_reader = VerifiedChunkReader::new(bad_parts, Some(archive.archive_sha256));
        let mut sink = Vec::new();
        assert!(bad_reader.read_to_end(&mut sink).is_err());
    }
}
