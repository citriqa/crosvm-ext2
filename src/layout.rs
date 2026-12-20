// Copyright 2026 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A prebuilt layout of an ext2 memory region: the region's metadata blocks and where each file
//! is mapped into it, written once (at build time) and used at every VM start instead of walking
//! the source directory again.
//!
//! A layout is a directory of two files:
//! - `metadata`: the region's non-zero blocks that are not file data (superblocks, group
//!   descriptors, bitmaps, inode tables, directories, indirect blocks, long symlinks), one after
//!   another;
//! - `mappings`: the region's size and the list of mappings that make up the region (everything
//!   else is zero). Each maps a range of `metadata` or of a file, named by its path relative to
//!   the file system's root directory.
//!
//! Both are mapped read-only, so their pages are shared by every VM using the layout. The layout
//! is only valid while the files below the root directory keep the contents and sizes they had
//! when it was built.
//!
//! `mappings` format, integers little-endian: the magic `MAGIC`, the region size (u32), the
//! number of mappings (u32), then per mapping its offset in the region (u64), its offset in the
//! source (u64), its length (u64), the length of the path (u32) and the path's bytes; an empty
//! path stands for `metadata`.

use std::ffi::OsStr;
use std::fs::File;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Read;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use anyhow::bail;
use anyhow::Context;
use anyhow::Result;
use base::MappedRegion;

use crate::builder::MemRegionWithMappingInfo;
use crate::BLOCK_SIZE;

/// File name of the metadata blocks in a layout directory.
pub const METADATA_FILE: &str = "metadata";
/// File name of the mapping list in a layout directory.
pub const MAPPINGS_FILE: &str = "mappings";
const MAGIC: &[u8; 8] = b"cvext2l1";

/// What a mapping maps into the region.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutSource {
    /// A range of the layout's `metadata` file.
    Metadata,
    /// A range of a file, by its path relative to the file system's root directory.
    File(PathBuf),
}

/// One range of the region.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutMapping {
    /// Offset in the region.
    pub mem_offset: u64,
    /// Offset in the source.
    pub file_offset: u64,
    /// Length of the range.
    pub length: u64,
    /// What is mapped.
    pub source: LayoutSource,
}

/// The parsed `mappings` file of a layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Size of the memory region.
    pub size: u32,
    /// The mappings that make up the region; the rest of it is zero.
    pub mappings: Vec<LayoutMapping>,
}

impl Layout {
    /// Reads the header of the `mappings` file of a layout: the region size and the number of
    /// mappings, without the mappings.
    pub fn read_header(mut r: impl Read) -> Result<(u32, u32)> {
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic).context("failed to read magic")?;
        if &magic != MAGIC {
            bail!("not an ext2 layout (magic {magic:?})");
        }
        let size = read_u32(&mut r)?;
        let count = read_u32(&mut r)?;
        Ok((size, count))
    }

    /// Reads the `mappings` file of a layout.
    pub fn read(r: impl Read) -> Result<Self> {
        let mut r = BufReader::new(r);
        let (size, count) = Self::read_header(&mut r)?;
        let mut mappings = Vec::with_capacity(count as usize);
        for i in 0..count {
            let mem_offset = read_u64(&mut r)?;
            let file_offset = read_u64(&mut r)?;
            let length = read_u64(&mut r)?;
            let path_len = read_u32(&mut r)? as usize;
            let mut path = vec![0u8; path_len];
            r.read_exact(&mut path)
                .with_context(|| format!("failed to read the path of mapping {i}"))?;
            let source = if path.is_empty() {
                LayoutSource::Metadata
            } else {
                let path = PathBuf::from(OsStr::from_bytes(&path));
                // Paths are resolved below the root directory: nothing may lead out of it.
                if !path.components().all(|c| matches!(c, Component::Normal(_))) {
                    bail!("mapping {i}: path {path:?} is not a plain relative path");
                }
                LayoutSource::File(path)
            };
            if mem_offset
                .checked_add(length)
                .is_none_or(|end| end > size as u64)
            {
                bail!("mapping {i} ({mem_offset} + {length}) exceeds the region ({size})");
            }
            mappings.push(LayoutMapping {
                mem_offset,
                file_offset,
                length,
                source,
            });
        }
        let mut rest = [0u8; 1];
        if r.read(&mut rest)? != 0 {
            bail!("trailing data after {count} mappings");
        }
        Ok(Layout { size, mappings })
    }

    fn write(&self, w: impl Write) -> Result<()> {
        let mut w = BufWriter::new(w);
        w.write_all(MAGIC)?;
        w.write_all(&self.size.to_le_bytes())?;
        let count: u32 = self.mappings.len().try_into().context("too many mappings")?;
        w.write_all(&count.to_le_bytes())?;
        for m in &self.mappings {
            w.write_all(&m.mem_offset.to_le_bytes())?;
            w.write_all(&m.file_offset.to_le_bytes())?;
            w.write_all(&m.length.to_le_bytes())?;
            let path: &[u8] = match &m.source {
                LayoutSource::Metadata => &[],
                LayoutSource::File(p) => p.as_os_str().as_bytes(),
            };
            let path_len: u32 = path.len().try_into().context("path too long")?;
            w.write_all(&path_len.to_le_bytes())?;
            w.write_all(path)?;
        }
        w.flush().context("failed to flush")?;
        Ok(())
    }
}

fn read_u32(r: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).context("truncated layout")?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64(r: &mut impl Read) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).context("truncated layout")?;
    Ok(u64::from_le_bytes(b))
}

impl MemRegionWithMappingInfo {
    /// Writes the region as a layout into the directory `dir`, which must exist. The region must
    /// have been built with `Builder::root_dir`, as the mappings name files relative to it.
    pub fn write_layout(&self, dir: &Path) -> Result<Layout> {
        let mem = self.mem();
        let size = mem.size();
        // SAFETY: `mem` is a valid mapping of `size` bytes, only read here.
        let region = unsafe { std::slice::from_raw_parts(mem.as_ptr(), size) };

        // File data is not in the region (it is mapped at VM start), so the region's non-zero
        // blocks are exactly its metadata. Consecutive ones become one mapping.
        let mut metadata = BufWriter::new(
            File::create(dir.join(METADATA_FILE)).context("failed to create metadata file")?,
        );
        let mut mappings = Vec::new();
        let mut metadata_len = 0u64;
        let mut run: Option<LayoutMapping> = None;
        // Blocks reserved for file data are skipped unread: reading them would allocate memory
        // for the whole region.
        let mut file_blocks: Vec<(usize, usize)> = self
            .mapping_info
            .iter()
            .map(|m| (m.mem_offset / BLOCK_SIZE, (m.mem_offset + m.length).div_ceil(BLOCK_SIZE)))
            .collect();
        file_blocks.sort_unstable();
        let mut next_file = file_blocks.iter().peekable();
        for (i, block) in region.chunks(BLOCK_SIZE).enumerate() {
            while next_file.next_if(|(_, end)| *end <= i).is_some() {}
            let in_file = next_file.peek().is_some_and(|(start, _)| *start <= i);
            if in_file || block.iter().all(|b| *b == 0) {
                mappings.extend(run.take());
                continue;
            }
            metadata.write_all(block)?;
            let mem_offset = (i * BLOCK_SIZE) as u64;
            match &mut run {
                Some(r) if r.mem_offset + r.length == mem_offset => r.length += BLOCK_SIZE as u64,
                _ => {
                    mappings.extend(run.take());
                    run = Some(LayoutMapping {
                        mem_offset,
                        file_offset: metadata_len,
                        length: BLOCK_SIZE as u64,
                        source: LayoutSource::Metadata,
                    });
                }
            }
            metadata_len += BLOCK_SIZE as u64;
        }
        mappings.extend(run.take());
        metadata
            .into_inner()
            .context("failed to write metadata file")?;

        for m in &self.mapping_info {
            mappings.push(LayoutMapping {
                mem_offset: m.mem_offset as u64,
                file_offset: m.file_offset as u64,
                length: m.length as u64,
                source: LayoutSource::File(m.path.clone()),
            });
        }

        let layout = Layout {
            size: size.try_into().context("region larger than 4 GiB")?,
            mappings,
        };
        layout
            .write(File::create(dir.join(MAPPINGS_FILE)).context("failed to create mappings file")?)
            .context("failed to write mappings file")?;
        Ok(layout)
    }
}
