// Copyright 2024 The ChromiumOS Authors
// Copyright 2026 citriqa
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Provides structs and logic to build ext2 file system with configurations.

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

use anyhow::bail;
use anyhow::Context;
use anyhow::Result;

use crate::arena::Arena;
use crate::arena::FileMappingInfo;
use crate::fs::Ext2;
use crate::mmap::MemoryMapping;
use crate::BLOCK_SIZE;

/// A struct to represent the configuration of an ext2 filesystem.
pub struct Builder {
    /// The number of blocks per group.
    pub blocks_per_group: u32,
    /// The number of inodes per group.
    pub inodes_per_group: u32,
    /// The size of the memory region.
    pub size: u32,
    /// The roof directory to be copied to the file system.
    pub root_dir: Option<PathBuf>,
    /// If set, only these entries of `root_dir` (names, not paths) are copied, instead of all of
    /// them.
    pub root_entries: Option<Vec<OsString>>,
    /// If set, the file system depends only on the contents of the copied tree and these values,
    /// not on when, where or by whom it is built: see `ReproducibleMetadata`.
    pub reproducible: Option<ReproducibleMetadata>,
}

/// Fixed values for the parts of an ext2 file system that otherwise come from the build's
/// environment. With them, directory entries are also added in the order of their names, not in
/// the order the host's file system lists them, so that block and inode numbers are the same on
/// every build; and the root directory keeps its defaults (mode 0555, no xattrs) instead of
/// taking those of `root_dir`, whose entries are all it takes.
#[derive(Clone, Copy, Debug)]
pub struct ReproducibleMetadata {
    /// Owner of every inode.
    pub uid: u32,
    /// Group of every inode.
    pub gid: u32,
    /// Access, change and modification time of every inode, and the superblock's mount and
    /// write time, in seconds since the epoch.
    pub time: u32,
    /// The file system's UUID.
    pub uuid: [u8; 16],
}

impl Default for Builder {
    fn default() -> Self {
        Self {
            blocks_per_group: 4096,
            inodes_per_group: 4096,
            size: 4096 * 4096,
            root_dir: None,
            root_entries: None,
            reproducible: None,
        }
    }
}

impl Builder {
    /// Validates field values and adjusts them if needed.
    fn validate(&mut self) -> Result<()> {
        let block_group_size = BLOCK_SIZE as u32 * self.blocks_per_group;
        if self.size < block_group_size {
            bail!(
            "memory size {} is too small to have a block group: block_size={},  block_per_group={}",
            self.size,
            BLOCK_SIZE,
            block_group_size
        );
        }
        if self.size % block_group_size != 0 {
            // Round down to the largest multiple of block_group_size that is smaller than self.size
            self.size = self.size.next_multiple_of(block_group_size) - block_group_size
        };
        Ok(())
    }

    /// Allocates memory region with the given configuration.
    pub fn allocate_memory(mut self) -> Result<MemRegion> {
        self.validate()
            .context("failed to validate the ext2 config")?;
        let mem = MemoryMapping::new_anonymous(self.size as usize)
            .context("failed to allocate memory for ext2")?;
        Ok(MemRegion { cfg: self, mem })
    }

    /// Builds memory region on the given shared memory (a memfd, for example), as large as it
    /// is.
    pub fn build_on_shm(self, shm: impl AsFd) -> Result<MemRegion> {
        // SAFETY: `stat` is plain data, zeroed is a valid value; `fstat` fills it and is checked.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `shm` is a valid descriptor for the call.
        if unsafe { libc::fstat(shm.as_fd().as_raw_fd(), &mut stat) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to get the size of the shared memory");
        }
        let size = usize::try_from(stat.st_size).context("shared memory size out of range")?;
        let mem = MemoryMapping::from_fd(shm, size)
            .context("failed to build MemoryMapping from shared memory")?;
        Ok(MemRegion { cfg: self, mem })
    }
}

/// Memory region for ext2 with its config.
pub struct MemRegion {
    cfg: Builder,
    mem: MemoryMapping,
}

impl MemRegion {
    /// Constructs an ext2 metadata by traversing `src_dir`.
    pub fn build_mmap_info(mut self) -> Result<MemRegionWithMappingInfo> {
        let arena = Arena::new(BLOCK_SIZE, &mut self.mem).context("failed to allocate arena")?;
        let mut ext2 = Ext2::new(&self.cfg, &arena).context("failed to create Ext2 struct")?;
        if let Some(dir) = &self.cfg.root_dir {
            ext2.copy_dirtree(&arena, dir, self.cfg.root_entries.as_deref())
                .context("failed to copy directory tree")?;
        } else if self.cfg.root_entries.is_some() {
            bail!("root_entries is set without root_dir");
        }
        if let Some(r) = &self.cfg.reproducible {
            ext2.set_owner_and_times(r.uid, r.gid, r.time);
        }
        ext2.copy_backup_metadata(&arena)
            .context("failed to copy metadata for backup")?;
        let mapping_info = arena.into_mapping_info();

        self.mem
            .msync()
            .context("failed to msyn of ext2's memory region")?;
        Ok(MemRegionWithMappingInfo {
            mem: self.mem,
            mapping_info,
        })
    }
}

/// Memory regions where ext2 metadata were written with information of mmap operations to be done.
pub struct MemRegionWithMappingInfo {
    mem: MemoryMapping,
    pub mapping_info: Vec<FileMappingInfo>,
}

impl MemRegionWithMappingInfo {
    /// The region holding the metadata; file data is not mapped yet.
    pub(crate) fn mem(&self) -> &MemoryMapping {
        &self.mem
    }

    /// Do mmap and returns the memory region where ext2 was created.
    pub fn do_mmap(self) -> Result<MemoryMapping> {
        let mut mem = self.mem;
        for FileMappingInfo {
            mem_offset,
            file,
            length,
            file_offset,
            ..
        } in self.mapping_info
        {
            mem.map_fd_read_only(
                mem_offset,
                length,
                &file,
                file_offset as u64, /* fd_offset */
            )
            .context("failed mmaping an fd for ext2")?;
        }

        Ok(mem)
    }
}
