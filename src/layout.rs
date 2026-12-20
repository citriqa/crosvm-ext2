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
//!   the file system's root directory, which `Layout::open` opens without leaving it.
//!
//! Both are mapped read-only, so their pages are shared by every VM using the layout. The layout
//! is only valid while the files below the root directory keep the contents and sizes they had
//! when it was built.
//!
//! `mappings` format, integers little-endian: the magic `MAGIC`, the region size (u32), the
//! number of mappings (u32), then per mapping its offset in the region (u64), its offset in the
//! source (u64), its length (u64), the length of the path (u32) and the path's bytes; an empty
//! path stands for `metadata`. Mappings are written in the order of their offsets in the region;
//! `Layout::read` takes them in any order.

use std::ffi::CString;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::io::BufWriter;
use std::io::Read;
use std::io::Write;
use std::ops::Deref;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use anyhow::bail;
use anyhow::Context;
use anyhow::Result;

use crate::builder::MemRegionWithFiles;
use crate::mmap::FileMapping;
use crate::BLOCK_SIZE;

/// File name of the metadata blocks in a layout directory.
pub const METADATA_FILE: &str = "metadata";
/// File name of the mapping list in a layout directory.
pub const MAPPINGS_FILE: &str = "mappings";
const MAGIC: &[u8; 8] = b"cvext2l1";
/// Length of the `mappings` header: the magic, the region size and the number of mappings.
const HEADER_LEN: usize = 16;
/// Length of a mapping's fixed fields: its offsets, its length and the length of its path.
const ENTRY_LEN: usize = 28;

/// What a mapping maps into the region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutSource {
    /// A range of the layout's `metadata` file.
    Metadata,
    /// A range of a file, by its path relative to the file system's root directory
    /// (`Layout::path`).
    File(LayoutPath),
}

/// The path of a file a layout maps: a range of the layout's path bytes, which hold all its paths
/// in one buffer rather than one allocation each (a closure has tens of thousands of files, and
/// the layout is read at every VM start).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutPath {
    start: u32,
    len: u32,
}

/// One range of the region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
#[derive(Debug)]
pub struct Layout {
    /// Size of the memory region.
    pub size: u32,
    /// The mappings that make up the region, in the order of their offsets in it; the rest of it
    /// is zero.
    pub mappings: Vec<LayoutMapping>,
    /// The bytes the mappings' `LayoutPath`s refer to.
    paths: LayoutBytes,
}

/// The bytes a layout's paths are in.
#[derive(Debug)]
enum LayoutBytes {
    /// In memory: a `mappings` file read (`Layout::read`) or the paths of a region's files.
    Read(Vec<u8>),
    /// A `mappings` file mapped (`Layout::map`).
    Mapped(FileMapping),
}

impl Deref for LayoutBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            LayoutBytes::Read(bytes) => bytes,
            LayoutBytes::Mapped(mapping) => mapping.as_slice(),
        }
    }
}

/// Layouts are equal if they map the same ranges from the same sources, wherever their paths are
/// kept.
impl PartialEq for Layout {
    fn eq(&self, other: &Self) -> bool {
        self.size == other.size
            && self.mappings.len() == other.mappings.len()
            && self.mappings.iter().zip(&other.mappings).all(|(a, b)| {
                a.mem_offset == b.mem_offset
                    && a.file_offset == b.file_offset
                    && a.length == b.length
                    && match (a.source, b.source) {
                        (LayoutSource::Metadata, LayoutSource::Metadata) => true,
                        (LayoutSource::File(pa), LayoutSource::File(pb)) => {
                            self.path(pa) == other.path(pb)
                        }
                        _ => false,
                    }
            })
    }
}

impl Eq for Layout {}

impl Layout {
    /// The path, relative to the file system's root directory, of a file the layout maps. It is
    /// as the layout's file has it, which may lead anywhere: open it with `Layout::open`.
    pub fn path(&self, path: LayoutPath) -> &Path {
        let start = path.start as usize;
        Path::new(OsStr::from_bytes(
            &self.paths[start..start + path.len as usize],
        ))
    }

    /// Opens a file the layout maps, read-only, below the root directory `root`: resolving its
    /// path leads neither out of `root` nor through a symlink, or fails (with `EXDEV` or
    /// `ELOOP`). The paths `write_layout` writes always pass: regular files reached through
    /// directories only. The kernel checks this as the file is opened, so a layout need not be
    /// checked before the first of its files is.
    pub fn open(&self, root: impl AsFd, path: LayoutPath) -> io::Result<File> {
        let path = CString::new(self.path(path).as_os_str().as_bytes())
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        // SAFETY: zeroed, `open_how` is valid; its fields are set below.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = (libc::O_RDONLY | libc::O_CLOEXEC) as u64;
        how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS;
        // SAFETY: openat2 reads the path and `how`, both valid for the call; the result is
        // checked.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                root.as_fd().as_raw_fd(),
                path.as_ptr(),
                &how as *const libc::open_how,
                std::mem::size_of::<libc::open_how>(),
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor, which nothing else owns. A descriptor fits in an int.
        Ok(unsafe { File::from_raw_fd(fd as RawFd) })
    }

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

    /// Reads the `mappings` file of a layout. Its paths stay in the bytes read, which the
    /// mappings refer to.
    pub fn read(mut r: impl Read) -> Result<Self> {
        let mut data = Vec::new();
        r.read_to_end(&mut data).context("failed to read")?;
        Self::parse(LayoutBytes::Read(data))
    }

    /// Maps the `mappings` file of a layout instead of reading it, so that its bytes, which the
    /// paths stay in, are the page cache's instead of a copy (about 0.8 ms less at every VM start
    /// for 2 MB).
    ///
    /// # Safety
    ///
    /// The file must keep its contents and size while the layout exists, as the files the layout
    /// maps must: a change shows in the paths, and a part cut off the file raises SIGBUS when
    /// they are read.
    pub unsafe fn map(file: &File) -> Result<Self> {
        let len = file.metadata().context("failed to get metadata")?.len();
        let len = usize::try_from(len).context("layout larger than the address space")?;
        // A header at least, which also keeps an empty file from the mapping (which fails).
        if len < HEADER_LEN {
            bail!("truncated layout");
        }
        // SAFETY: the file stays unchanged while the layout, which holds the mapping, exists
        // (the caller's promise).
        let mapping = unsafe { FileMapping::new(file, len) }.context("failed to map")?;
        Self::parse(LayoutBytes::Mapped(mapping))
    }

    /// The layout of the `mappings` file in `data`.
    fn parse(data: LayoutBytes) -> Result<Self> {
        let (size, count) = Self::read_header(&data[..])?;
        // The file is at most 4 GiB, so that `LayoutPath` can refer to it with u32 offsets.
        u32::try_from(data.len()).context("layout larger than 4 GiB")?;
        let mut mappings = Vec::with_capacity(count as usize);
        let mut pos = HEADER_LEN;
        for i in 0..count {
            let entry = data.get(pos..pos + ENTRY_LEN).context("truncated layout")?;
            let field = |at: usize| u64::from_le_bytes(entry[at..at + 8].try_into().unwrap());
            let (mem_offset, file_offset, length) = (field(0), field(8), field(16));
            let path_len = u32::from_le_bytes(entry[24..28].try_into().unwrap());
            pos += ENTRY_LEN;
            let path = data
                .get(pos..pos + path_len as usize)
                .context("truncated layout")?;
            // A path is not checked here: `Layout::open` keeps it below the root directory.
            let source = if path.is_empty() {
                LayoutSource::Metadata
            } else {
                LayoutSource::File(LayoutPath {
                    start: pos as u32,
                    len: path_len,
                })
            };
            pos += path_len as usize;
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
        if pos != data.len() {
            bail!("trailing data after {count} mappings");
        }
        into_region_order(&mut mappings);
        Ok(Layout {
            size,
            mappings,
            paths: data,
        })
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
            let path: &[u8] = match m.source {
                LayoutSource::Metadata => &[],
                LayoutSource::File(p) => self.path(p).as_os_str().as_bytes(),
            };
            let path_len: u32 = path.len().try_into().context("path too long")?;
            w.write_all(&path_len.to_le_bytes())?;
            w.write_all(path)?;
        }
        w.flush().context("failed to flush")?;
        Ok(())
    }
}

/// Puts `mappings` in the order of their offsets in the region, unless they are already: layouts
/// are written so, and checking takes one pass where sorting tens of thousands of mappings takes
/// about 0.4 ms of every VM start. Layouts written before carry the metadata's mappings first.
fn into_region_order(mappings: &mut [LayoutMapping]) {
    if !mappings.is_sorted_by_key(|m| m.mem_offset) {
        mappings.sort_unstable_by_key(|m| m.mem_offset);
    }
}

fn read_u32(r: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).context("truncated layout")?;
    Ok(u32::from_le_bytes(b))
}

impl MemRegionWithFiles {
    /// The layout of the region's files only (`LayoutSource::File`).
    pub(crate) fn file_layout(&self) -> Result<Layout> {
        let mut paths = Vec::new();
        let mut mappings = Vec::with_capacity(self.files().len());
        for m in self.files() {
            let bytes = m.path.as_os_str().as_bytes();
            let path = LayoutPath {
                start: paths.len().try_into().context("paths longer than 4 GiB")?,
                len: bytes.len().try_into().context("path too long")?,
            };
            paths.extend_from_slice(bytes);
            mappings.push(LayoutMapping {
                mem_offset: m.mem_offset as u64,
                file_offset: m.file_offset as u64,
                length: m.length as u64,
                source: LayoutSource::File(path),
            });
        }
        into_region_order(&mut mappings);
        Ok(Layout {
            size: self
                .mem()
                .size()
                .try_into()
                .context("region larger than 4 GiB")?,
            mappings,
            paths: LayoutBytes::Read(paths),
        })
    }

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
            .files()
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

        // The files' paths are the only ones in the layout.
        let files = self.file_layout()?;
        mappings.extend(files.mappings);
        into_region_order(&mut mappings);
        let layout = Layout {
            size: files.size,
            mappings,
            paths: files.paths,
        };
        layout
            .write(File::create(dir.join(MAPPINGS_FILE)).context("failed to create mappings file")?)
            .context("failed to write mappings file")?;
        Ok(layout)
    }
}
