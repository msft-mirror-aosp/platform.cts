/*
 * Copyright (C) 2026 The Android Open Source Project
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *      http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Restore original package from a chunked directory.

#![allow(clippy::unnecessary_sort_by)]

use anyhow::{Context, Result};
use clap::Parser;
use cts_chunker::chunk_util::{self, IndexEntry};
use cts_chunker::disk::{self, RestoreMode};
use cts_chunker::writeback::WritebackBatch;
use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirEntryExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// In sequential mode, restored data is written back to disk each time this
/// many bytes have been written. Large enough for the disk to write most
/// batches in one pass, small enough to stay far below the kernel's dirty
/// limits.
const WRITEBACK_BATCH_BYTES: u64 = 128 << 20;

/// In sequential mode, the kernel is asked to read this many chunk blobs ahead
/// of the restore.
const PREFETCH_BLOBS: u32 = 256;

/// Environment variable that overrides [`PREFETCH_BLOBS`]; 0 disables
/// prefetching.
const PREFETCH_ENV: &str = "CTS_RESTORER_PREFETCH";

#[derive(Parser, Debug)]
struct Args {
    #[arg(long, help = "Path to the chunked directory")]
    chunked_dir_path: PathBuf,

    #[arg(long, help = "Path to output directory where files will be restored")]
    output_dir_path: PathBuf,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let chunked_dir_path = args.chunked_dir_path;
    let restored_dir = args.output_dir_path;

    // 1. Parse index JSON file directly from the chunked directory
    println!("Loading the index file _chunks_index.json from {:?}", chunked_dir_path);
    let index_path = chunked_dir_path.join(chunk_util::CHUNKS_INDEX_FILENAME);
    let index_file = fs::File::open(&index_path)
        .with_context(|| format!("Unable to locate required index catalog at: {:?}", index_path))?;
    let reader = std::io::BufReader::new(index_file);
    let index: Vec<IndexEntry> =
        serde_json::from_reader(reader).with_context(|| "Index catalog parsing failed")?;

    // 2. Restore filesystem items
    println!("Restoring modules to {:?}", restored_dir);
    let restore_start_time = Instant::now();
    fs::create_dir_all(&restored_dir).with_context(|| {
        format!("Failed creating restored destination folder: {:?}", restored_dir)
    })?;
    let chunks_dir = chunked_dir_path.join(chunk_util::CHUNKS_DIR_NAME);

    let mut files = Vec::new();
    let mut symlinks = Vec::new();

    for entry in index {
        if entry.symlink_target.is_some() {
            symlinks.push(entry);
        } else {
            files.push(entry);
        }
    }

    // Pre-create all unique parent directories beforehand in a single thread
    // to avoid concurrent create_dir_all call contention in the worker threads.
    let mut parent_dirs = std::collections::HashSet::new();
    for entry in &files {
        let target_path = restored_dir.join(&entry.path);
        if let Some(parent) = target_path.parent() {
            parent_dirs.insert(parent.to_path_buf());
        }
    }

    let mut parent_dirs: Vec<std::path::PathBuf> = parent_dirs.into_iter().collect();
    parent_dirs.sort_by(|a, b| a.as_os_str().len().cmp(&b.as_os_str().len()));

    for parent in parent_dirs {
        if !parent.exists() {
            fs::create_dir_all(&parent)
                .with_context(|| format!("Failed to create parent directory: {:?}", parent))?;
        }
    }

    let (mode, reason) = restore_mode(&chunks_dir, &restored_dir);
    if mode == RestoreMode::Sequential {
        let prefetch_blobs = prefetch_blobs();
        println!(
            "Restoring files one at a time, reading {} blobs ahead and writing back every {} MiB ({})",
            prefetch_blobs,
            WRITEBACK_BATCH_BYTES >> 20,
            reason
        );
        restore_sequentially(
            files,
            &chunks_dir,
            &restored_dir,
            prefetch_blobs,
            WRITEBACK_BATCH_BYTES,
        )?;
    } else {
        restore_in_parallel(files, &chunks_dir, &restored_dir, reason)?;
    }

    // Second pass: restore symlinks once parent folders are fully populated (sequential since they are fast)
    for entry in &symlinks {
        let rel_path = &entry.path;
        let target_path = restored_dir.join(rel_path);
        let link_target = entry.symlink_target.as_ref().unwrap();

        // Clean up any stale/existing items
        if target_path.exists() || target_path.is_symlink() {
            fs::remove_file(&target_path).with_context(|| {
                format!("Failed removing existing path element: {:?}", target_path)
            })?;
        }

        if let Some(parent) = target_path.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent)?;
            }
        }

        // Recreate symlink
        std::os::unix::fs::symlink(link_target, &target_path).with_context(|| {
            format!("Symlink mapping failed from {:?} to {:?}", link_target, target_path)
        })?;
    }
    println!("Restoring modules took {:.2}s", restore_start_time.elapsed().as_secs_f64());

    // 3. Clean up the chunked directory after successful restoration.
    //
    // Unlinking the index is the commit point that cts-tradefed relies on:
    // while the index exists every chunk blob is intact and the restore can be
    // re-run; once it is gone testcases/ is complete. It must therefore be
    // unlinked on its own, before any blob is deleted, and the restored data
    // must be on disk first so a host crash cannot leave a missing index next
    // to truncated files.
    // syncfs flushes only the filesystem holding the restored tree (rather
    // than every mount on the host, as sync would) and reports writeback
    // errors, so a failed flush aborts before the commit point.
    let restored_dir_file = fs::File::open(&restored_dir)
        .with_context(|| format!("Failed to open restored directory: {:?}", restored_dir))?;
    nix::unistd::syncfs(restored_dir_file.as_raw_fd())
        .with_context(|| format!("Failed to sync restored directory: {:?}", restored_dir))?;
    fs::remove_file(&index_path)
        .with_context(|| format!("Failed to remove index catalog: {:?}", index_path))?;
    fs::File::open(&chunked_dir_path)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("Failed to sync chunked directory: {:?}", chunked_dir_path))?;

    println!("Cleaning up the chunked directory: {:?}", chunked_dir_path);
    let clean_up_start_time = Instant::now();
    if mode == RestoreMode::Sequential {
        remove_dir_in_inode_order(&chunked_dir_path)
    } else {
        parallel_remove_dir_all(&chunked_dir_path)
    }
    .with_context(|| format!("Failed to clean up chunked directory: {:?}", chunked_dir_path))?;
    println!(
        "Cleaning up the chunked directory took {:.2}s",
        clean_up_start_time.elapsed().as_secs_f64()
    );

    Ok(())
}

/// Chooses how to restore files, see [`disk`]: sequentially if the chunks or
/// the restored tree are on a rotational disk, in parallel otherwise.
/// `CTS_RESTORER_MODE=sequential|parallel` overrides that.
fn restore_mode(chunks_dir: &Path, restored_dir: &Path) -> (RestoreMode, &'static str) {
    let requested = match std::env::var(disk::RESTORE_MODE_ENV) {
        Ok(value) => RestoreMode::parse(&value).unwrap_or_else(|| {
            eprintln!(
                "Warning: ignoring {}={:?}, expected auto, sequential or parallel",
                disk::RESTORE_MODE_ENV,
                value
            );
            RestoreMode::Auto
        }),
        Err(_) => RestoreMode::Auto,
    };
    let rotational = match (disk::is_rotational(chunks_dir), disk::is_rotational(restored_dir)) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    };
    requested.resolve(rotational)
}

/// Returns the number of blobs to prefetch in sequential mode:
/// [`PREFETCH_BLOBS`], unless overridden with `CTS_RESTORER_PREFETCH`.
fn prefetch_blobs() -> u32 {
    match std::env::var(PREFETCH_ENV) {
        Ok(value) => value.trim().parse().unwrap_or_else(|_| {
            eprintln!("Warning: ignoring {}={:?}, expected a number of blobs", PREFETCH_ENV, value);
            PREFETCH_BLOBS
        }),
        Err(_) => PREFETCH_BLOBS,
    }
}

/// Restores files one at a time, in index order. Chunk blobs are numbered in
/// that order, so the reads follow the blobs' order on disk, with the kernel
/// reading `prefetch_blobs` blobs ahead. Restored data is written back each
/// time `writeback_bytes` have accumulated, instead of competing with the
/// reads for the disk head.
fn restore_sequentially(
    files: Vec<IndexEntry>,
    chunks_dir: &Path,
    restored_dir: &Path,
    prefetch_blobs: u32,
    writeback_bytes: u64,
) -> Result<()> {
    let mut prefetcher = chunk_util::BlobPrefetcher::new(chunks_dir, prefetch_blobs);
    let mut batch = WritebackBatch::new(restored_dir, writeback_bytes)?;
    for entry in files {
        let target_path = restored_dir.join(&entry.path);
        let mut file = chunk_util::create_restore_target(&target_path)?;
        for chunk in &entry.chunks {
            // Advancing per chunk keeps the prefetch window the same number
            // of blobs ahead of the reads, however large the file is.
            prefetcher.advance_past(chunk.blob);
            let data = chunk_util::read_blob(chunks_dir, chunk.blob)
                .with_context(|| format!("Restoration failed for item: {:?}", target_path))?;
            file.write_all(&data)
                .with_context(|| format!("Failed to write restored file: {:?}", target_path))?;
            batch.add_bytes(data.len() as u64)?;
        }
        file.set_permissions(fs::Permissions::from_mode(entry.mode)).with_context(|| {
            format!("Failed applying permissions configuration on: {:?}", target_path)
        })?;
        batch.add_file(target_path);
    }
    batch.flush()
}

/// Restores files with a pool of worker threads, leaving writeback to the
/// kernel.
fn restore_in_parallel(
    files: Vec<IndexEntry>,
    chunks_dir: &Path,
    restored_dir: &Path,
    reason: &str,
) -> Result<()> {
    let num_workers = std::thread::available_parallelism()
        .map(|n| n.get() * 4) // Multi-threaded I/O bound tasks benefit from high concurrency
        .unwrap_or(32)
        .max(4);
    println!("Restoring files with {} workers ({})", num_workers, reason);

    let (tx, rx) = std::sync::mpsc::channel::<IndexEntry>();
    let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));

    let mut workers = Vec::with_capacity(num_workers);
    for _ in 0..num_workers {
        let rx_clone = rx.clone();
        let chunks_dir_clone = chunks_dir.to_path_buf();
        let restored_dir_clone = restored_dir.to_path_buf();

        workers.push(std::thread::spawn(move || -> Result<()> {
            loop {
                let entry = {
                    let rx_lock = rx_clone
                        .lock()
                        .map_err(|e| anyhow::anyhow!("Mutex lock poisoned: {}", e))?;
                    match rx_lock.recv() {
                        Ok(item) => item,
                        Err(_) => break, // Channel is closed/empty
                    }
                };

                let target_path = restored_dir_clone.join(&entry.path);
                let chunks = entry.chunks.clone();

                chunk_util::restore_file(&target_path, &chunks_dir_clone, &chunks)
                    .with_context(|| format!("Restoration failed for item: {:?}", target_path))?;

                // Restore exact permission modes
                fs::set_permissions(&target_path, fs::Permissions::from_mode(entry.mode))
                    .with_context(|| {
                        format!("Failed applying permissions configuration on: {:?}", target_path)
                    })?;
            }
            Ok(())
        }));
    }

    // Send files to worker threads
    for entry in files {
        let _ = tx.send(entry);
    }
    drop(tx); // Signal threads that no more files are coming

    // Wait for all workers to finish and check for errors
    for worker in workers {
        match worker.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(e) => anyhow::bail!("Worker thread panicked: {:?}", e),
        }
    }
    Ok(())
}

/// Parallelized version of `fs::remove_dir_all` to handle directories with
/// hundreds of thousands of files efficiently by distributing unlinking tasks
/// across multiple worker threads.
fn parallel_remove_dir_all(path: &std::path::Path) -> std::io::Result<()> {
    if !path.exists() {
        return Ok(());
    }

    let mut files = Vec::new();
    let mut dirs = Vec::new();

    // Helper to recursively collect files and directories.
    fn collect(
        p: &std::path::Path,
        files: &mut Vec<std::path::PathBuf>,
        dirs: &mut Vec<std::path::PathBuf>,
    ) -> std::io::Result<()> {
        if p.is_dir() {
            dirs.push(p.to_path_buf());
            for entry in std::fs::read_dir(p)? {
                let entry = entry?;
                collect(&entry.path(), files, dirs)?;
            }
        } else {
            files.push(p.to_path_buf());
        }
        Ok(())
    }

    collect(path, &mut files, &mut dirs)?;

    let num_workers =
        std::thread::available_parallelism().map(|n| n.get() * 4).unwrap_or(32).max(4);

    let mut worker_files = vec![Vec::new(); num_workers];
    for (i, file) in files.into_iter().enumerate() {
        worker_files[i % num_workers].push(file);
    }

    let mut workers = Vec::with_capacity(num_workers);
    for chunk in worker_files {
        workers.push(std::thread::spawn(move || {
            for file in chunk {
                let _ = std::fs::remove_file(file);
            }
        }));
    }

    for worker in workers {
        let _ = worker.join();
    }

    // Sort directories by path length in descending order to delete deepest first.
    dirs.sort_by(|a, b| b.as_os_str().len().cmp(&a.as_os_str().len()));

    for dir in dirs {
        std::fs::remove_dir(dir)?;
    }

    Ok(())
}

/// Removes the chunked directory from a single thread, deleting the blobs in
/// inode number order like GNU rm does in large directories. On a rotational
/// disk that updates the inode tables roughly in disk order, instead of in the
/// pseudo-random order of the directory listing by many threads at once.
fn remove_dir_in_inode_order(path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let chunks_dir = path.join(chunk_util::CHUNKS_DIR_NAME);
    if chunks_dir.is_dir() {
        let mut blobs = fs::read_dir(&chunks_dir)?
            .map(|entry| entry.map(|entry| (entry.ino(), entry.path())))
            .collect::<std::io::Result<Vec<_>>>()?;
        blobs.sort_unstable();
        for (_, blob) in blobs {
            // Like parallel_remove_dir_all, leave anything that cannot be
            // removed to the final remove_dir_all, which reports it.
            let _ = fs::remove_file(blob);
        }
    }
    fs::remove_dir_all(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cts_chunker::chunk_util::BlobWriter;
    use tempfile::TempDir;

    /// Returns `len` pseudo-random bytes, so that FastCDC finds varied chunk boundaries.
    fn random_bytes(seed: u64, len: usize) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 24) as u8
            })
            .collect()
    }

    /// A source tree chunked like cts_chunker does, with an empty restore
    /// destination.
    struct Fixture {
        _dir: TempDir,
        source: PathBuf,
        chunks: PathBuf,
        restored: PathBuf,
        index: Vec<IndexEntry>,
    }

    /// Creates files that share chunks, including an empty, an executable and
    /// a read-only file, and chunks them with an 8 KiB average chunk size.
    fn fixture() -> Fixture {
        let dir = TempDir::new().unwrap();
        let source = dir.path().join("source");
        let chunks = dir.path().join("chunked").join(chunk_util::CHUNKS_DIR_NAME);
        let restored = dir.path().join("restored");
        let shared = random_bytes(1, 300_000);
        let files = [
            ("a/one.bin", shared.clone(), 0o644),
            ("a/two.bin", random_bytes(2, 70_000), 0o644),
            ("b/copy.bin", shared.clone(), 0o644),
            ("b/mixed.bin", [random_bytes(3, 50_000), shared].concat(), 0o600),
            ("b/empty", Vec::new(), 0o644),
            ("c/run.sh", b"#!/bin/sh\necho hi\n".to_vec(), 0o755),
            ("c/ro.txt", b"read only\n".to_vec(), 0o444),
        ];
        let mut blobs = BlobWriter::new(&chunks).unwrap();
        let mut index = Vec::new();
        for (path, data, mode) in files {
            let file = source.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, &data).unwrap();
            let file_chunks = chunk_util::chunk_file(&file, &mut blobs, 8).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
            index.push(IndexEntry {
                path: path.to_string(),
                mode: 0o100000 | mode,
                symlink_target: None,
                chunks: file_chunks,
            });
        }
        fs::create_dir_all(&restored).unwrap();
        Fixture { _dir: dir, source, chunks, restored, index }
    }

    /// Checks that every file was restored with the source's contents and
    /// permissions.
    fn assert_restored(fixture: &Fixture) {
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        for entry in &fixture.index {
            let source = fixture.source.join(&entry.path);
            let restored = fixture.restored.join(&entry.path);
            assert_eq!(fs::read(&restored).unwrap(), fs::read(&source).unwrap(), "{}", entry.path);
            assert_eq!(mode(&restored), mode(&source), "{}", entry.path);
        }
    }

    #[test]
    fn test_restore_sequentially() {
        let fixture = fixture();
        // A small window and batch make the restore prefetch while it reads
        // large files and write back in the middle of them.
        restore_sequentially(
            fixture.index.clone(),
            &fixture.chunks,
            &fixture.restored,
            4,
            64 << 10,
        )
        .unwrap();
        assert_restored(&fixture);
    }

    #[test]
    fn test_restore_sequentially_without_prefetching() {
        let fixture = fixture();
        restore_sequentially(fixture.index.clone(), &fixture.chunks, &fixture.restored, 0, 1 << 30)
            .unwrap();
        assert_restored(&fixture);
    }

    #[test]
    fn test_restore_in_parallel() {
        let fixture = fixture();
        restore_in_parallel(fixture.index.clone(), &fixture.chunks, &fixture.restored, "test")
            .unwrap();
        assert_restored(&fixture);
    }

    #[test]
    fn test_remove_dir_in_inode_order() {
        let fixture = fixture();
        let chunked = fixture.chunks.parent().unwrap();
        fs::write(chunked.join("leftover"), "data").unwrap();
        remove_dir_in_inode_order(chunked).unwrap();
        assert!(!chunked.exists());
        // Removing a directory that is already gone succeeds.
        remove_dir_in_inode_order(chunked).unwrap();
    }
}
