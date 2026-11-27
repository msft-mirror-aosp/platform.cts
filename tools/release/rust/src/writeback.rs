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

//! Left to the kernel, a restore that writes tens of gigabytes builds up
//! gigabytes of dirty pages. Once the system-wide dirty limit is reached, the
//! kernel throttles every process that writes, not just the restorer, and the
//! restored files push other programs' data out of the page cache. On a
//! rotational disk, background writeback also interleaves with the restore's
//! reads, so both pay seeks. [`WritebackBatch`] instead writes the restored
//! data to disk whenever a batch has accumulated, waits for it, and drops the
//! restored files from the page cache.

use anyhow::{Context, Result};
use nix::fcntl::{posix_fadvise, PosixFadviseAdvice};
use nix::unistd::syncfs;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// Writes restored data back to disk each time `max_bytes` have been written
/// since the previous writeback, even in the middle of a large file.
pub struct WritebackBatch {
    /// The root of the restored tree, which names its filesystem to syncfs.
    root: fs::File,
    /// Files restored completely since the previous writeback. Only their
    /// paths are kept, so the number of open files stays bounded no matter
    /// how many small files a batch holds.
    restored: Vec<PathBuf>,
    bytes: u64,
    max_bytes: u64,
}

impl WritebackBatch {
    /// Creates a batch for files restored under `root`, all of which must be
    /// on the filesystem of `root`.
    pub fn new(root: &Path, max_bytes: u64) -> Result<Self> {
        let root = fs::File::open(root)
            .with_context(|| format!("Failed to open restored directory: {:?}", root))?;
        Ok(Self { root, restored: Vec::new(), bytes: 0, max_bytes })
    }

    /// Returns the number of completely restored files waiting to be written
    /// back.
    pub fn pending_files(&self) -> usize {
        self.restored.len()
    }

    /// Accounts for `len` more bytes written to restored files, and writes
    /// everything back once the batch is full.
    pub fn add_bytes(&mut self, len: u64) -> Result<()> {
        self.bytes += len;
        if self.bytes >= self.max_bytes {
            self.flush()?;
        }
        Ok(())
    }

    /// Records a completely restored file, to be dropped from the page cache
    /// once it has been written back.
    pub fn add_file(&mut self, path: PathBuf) {
        self.restored.push(path);
    }

    /// Writes all restored data to disk, waits until that is done, and drops
    /// the completely restored files from the page cache.
    pub fn flush(&mut self) -> Result<()> {
        // Without new data, the recorded files were already written back by
        // the previous flush, e.g. a file whose last chunk filled the batch.
        if self.bytes > 0 {
            // syncfs writes back the filesystem's dirty files roughly in the
            // order they were dirtied, so the batch goes out in restore order.
            // It also writes back other programs' dirty data on the
            // filesystem, which the kernel would otherwise write a little
            // later.
            syncfs(self.root.as_raw_fd()).context("Failed to write back restored files")?;
            self.bytes = 0;
        }
        for path in self.restored.drain(..) {
            // Dropping the pages only spares other programs' cached data, so
            // failing to reopen the file or to drop its pages is harmless.
            if let Ok(file) = fs::File::open(&path) {
                let _ =
                    posix_fadvise(file.as_raw_fd(), 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(dir: &Path, name: &str, byte: u8, len: usize) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, vec![byte; len]).unwrap();
        path
    }

    #[test]
    fn test_flushes_only_at_the_byte_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut batch = WritebackBatch::new(dir.path(), 100).unwrap();
        // Many small files do not trigger a writeback on their own.
        for i in 0..300u16 {
            batch.add_file(write_file(dir.path(), &format!("small{}", i), 1, 0));
        }
        batch.add_bytes(60).unwrap();
        assert_eq!(batch.pending_files(), 300);
        batch.add_bytes(60).unwrap();
        assert_eq!(batch.pending_files(), 0);
    }

    #[test]
    fn test_flushes_in_the_middle_of_a_large_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut batch = WritebackBatch::new(dir.path(), 100).unwrap();
        batch.add_file(write_file(dir.path(), "done", 1, 10));
        batch.add_bytes(10).unwrap();
        // Chunks of a file that is still being written cross the limit.
        batch.add_bytes(50).unwrap();
        assert_eq!(batch.pending_files(), 1);
        batch.add_bytes(50).unwrap();
        assert_eq!(batch.pending_files(), 0);
    }

    #[test]
    fn test_flushed_files_keep_their_contents() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut batch = WritebackBatch::new(dir.path(), 10_000).unwrap();
        for i in 0..7u8 {
            batch.add_file(write_file(dir.path(), &format!("f{}", i), i, 4000));
            batch.add_bytes(4000).unwrap();
        }
        batch.flush().unwrap();
        assert_eq!(batch.pending_files(), 0);
        for i in 0..7u8 {
            assert_eq!(fs::read(dir.path().join(format!("f{}", i))).unwrap(), vec![i; 4000]);
        }
    }

    #[test]
    fn test_flushing_without_new_data() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut batch = WritebackBatch::new(dir.path(), 100).unwrap();
        batch.flush().unwrap();
        batch.add_file(write_file(dir.path(), "empty", 0, 0));
        batch.flush().unwrap();
        assert_eq!(batch.pending_files(), 0);
        // The last chunk of a file fills the batch, so the file is recorded
        // after its data has been written back.
        let full = write_file(dir.path(), "full", 1, 100);
        batch.add_bytes(100).unwrap();
        batch.add_file(full.clone());
        assert_eq!(batch.pending_files(), 1);
        batch.flush().unwrap();
        assert_eq!(batch.pending_files(), 0);
        assert_eq!(fs::read(&full).unwrap(), vec![1; 100]);
    }
}
