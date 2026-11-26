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

//! A restore reads every chunk blob and writes tens of gigabytes. On an SSD,
//! many files in flight at once make that fast. On a rotational disk they make
//! nearly every request pay a seek: the reads of many files and the writeback
//! of their outputs pull the disk head in different directions, and the deep
//! request queue stalls every other program that uses the disk. There, files
//! are better restored one at a time, in the order the blobs were numbered.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Environment variable that overrides the restore mode: `auto` (the
/// default), `sequential` or `parallel`.
pub const RESTORE_MODE_ENV: &str = "CTS_RESTORER_MODE";

/// How the restorer schedules its disk I/O.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreMode {
    /// Sequential when the restore touches a rotational disk, parallel
    /// otherwise.
    Auto,
    /// One file at a time, in index order, with batched writeback.
    Sequential,
    /// Many files at a time, with writeback left to the kernel.
    Parallel,
}

impl RestoreMode {
    /// Parses a value of [`RESTORE_MODE_ENV`]. An empty value means
    /// [`RestoreMode::Auto`]; unrecognized values yield `None`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "" | "auto" => Some(RestoreMode::Auto),
            "sequential" => Some(RestoreMode::Sequential),
            "parallel" => Some(RestoreMode::Parallel),
            _ => None,
        }
    }

    /// Resolves [`RestoreMode::Auto`], given whether the restore touches a
    /// rotational disk (see [`is_rotational`]). Returns the mode to use,
    /// which is never `Auto`, and the reason for it.
    pub fn resolve(self, rotational: Option<bool>) -> (RestoreMode, &'static str) {
        match (self, rotational) {
            (RestoreMode::Sequential, _) => (RestoreMode::Sequential, "set by CTS_RESTORER_MODE"),
            (RestoreMode::Parallel, _) => (RestoreMode::Parallel, "set by CTS_RESTORER_MODE"),
            (RestoreMode::Auto, Some(true)) => (RestoreMode::Sequential, "rotational disk"),
            (RestoreMode::Auto, Some(false)) => (RestoreMode::Parallel, "non-rotational disk"),
            (RestoreMode::Auto, None) => (RestoreMode::Parallel, "unknown disk type"),
        }
    }
}

/// Reports whether `path` is stored on a rotational block device: `Some(true)`
/// for spinning disks, `Some(false)` for SSDs, and `None` when it cannot be
/// determined, e.g. for network filesystems, FUSE, overlayfs or btrfs.
pub fn is_rotational(path: &Path) -> Option<bool> {
    let (major, minor) = dev_major_minor(fs::metadata(path).ok()?.dev());
    rotational_from_sysfs(Path::new("/sys"), major, minor)
}

/// Splits a Linux `dev_t` into its major and minor numbers, like glibc's
/// `major()` and `minor()`.
fn dev_major_minor(dev: u64) -> (u64, u64) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & 0xffff_f000);
    let minor = (dev & 0xff) | ((dev >> 12) & 0xffff_ff00);
    (major, minor)
}

/// Reads the `rotational` queue attribute of block device `major:minor` from
/// the sysfs tree mounted at `sys_root`.
fn rotational_from_sysfs(sys_root: &Path, major: u64, minor: u64) -> Option<bool> {
    // Major 0 is used for anonymous devices (NFS, FUSE, overlayfs, tmpfs,
    // btrfs, ...) that have no single backing block device.
    if major == 0 {
        return None;
    }
    let dev_dir = sys_root.join(format!("dev/block/{}:{}", major, minor));
    // Whole disks and dm/md devices have their own queue directory. The
    // directory of a partition sits inside the one of its disk, and the kernel
    // resolves ".." against the symlink target, so "../queue" is the disk's.
    [dev_dir.join("queue/rotational"), dev_dir.join("../queue/rotational")]
        .iter()
        .find_map(|path| fs::read_to_string(path).ok())
        .map(|value| value.trim() == "1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    #[test]
    fn test_mode_parse() {
        assert_eq!(RestoreMode::parse(""), Some(RestoreMode::Auto));
        assert_eq!(RestoreMode::parse("auto"), Some(RestoreMode::Auto));
        assert_eq!(RestoreMode::parse(" sequential\n"), Some(RestoreMode::Sequential));
        assert_eq!(RestoreMode::parse("parallel"), Some(RestoreMode::Parallel));
        assert_eq!(RestoreMode::parse("serial"), None);
    }

    #[test]
    fn test_auto_is_sequential_only_on_rotational_disks() {
        assert_eq!(RestoreMode::Auto.resolve(Some(true)).0, RestoreMode::Sequential);
        assert_eq!(RestoreMode::Auto.resolve(Some(false)).0, RestoreMode::Parallel);
        assert_eq!(RestoreMode::Auto.resolve(None).0, RestoreMode::Parallel);
    }

    #[test]
    fn test_explicit_modes_ignore_the_disk_type() {
        for rotational in [Some(true), Some(false), None] {
            assert_eq!(RestoreMode::Sequential.resolve(rotational).0, RestoreMode::Sequential);
            assert_eq!(RestoreMode::Parallel.resolve(rotational).0, RestoreMode::Parallel);
        }
    }

    /// Builds a `dev_t` like glibc's `makedev()`.
    fn makedev(major: u64, minor: u64) -> u64 {
        ((major & 0xfff) << 8)
            | ((major & 0xffff_f000) << 32)
            | (minor & 0xff)
            | ((minor & 0xffff_ff00) << 12)
    }

    #[test]
    fn test_dev_major_minor_round_trips() {
        for (major, minor) in [(8, 2), (259, 3), (253, 0), (0x12345, 0x6789a)] {
            assert_eq!(dev_major_minor(makedev(major, minor)), (major, minor));
        }
    }

    /// Builds a minimal sysfs tree with a rotational disk sda (8:0) holding
    /// partition sda2 (8:2), and a non-rotational disk nvme0n1 (259:0).
    fn fake_sysfs() -> TempDir {
        let sys = TempDir::new().unwrap();
        let root = sys.path();
        fs::create_dir_all(root.join("devices/sda/sda2")).unwrap();
        fs::create_dir_all(root.join("devices/sda/queue")).unwrap();
        fs::write(root.join("devices/sda/queue/rotational"), "1\n").unwrap();
        fs::create_dir_all(root.join("devices/nvme0n1/queue")).unwrap();
        fs::write(root.join("devices/nvme0n1/queue/rotational"), "0\n").unwrap();
        fs::create_dir_all(root.join("dev/block")).unwrap();
        symlink("../../devices/sda", root.join("dev/block/8:0")).unwrap();
        symlink("../../devices/sda/sda2", root.join("dev/block/8:2")).unwrap();
        symlink("../../devices/nvme0n1", root.join("dev/block/259:0")).unwrap();
        sys
    }

    #[test]
    fn test_rotational_from_sysfs() {
        let sys = fake_sysfs();
        assert_eq!(rotational_from_sysfs(sys.path(), 8, 0), Some(true));
        // A partition reports the queue attributes of its disk.
        assert_eq!(rotational_from_sysfs(sys.path(), 8, 2), Some(true));
        assert_eq!(rotational_from_sysfs(sys.path(), 259, 0), Some(false));
        assert_eq!(rotational_from_sysfs(sys.path(), 8, 5), None);
        assert_eq!(rotational_from_sysfs(sys.path(), 0, 42), None);
    }
}
