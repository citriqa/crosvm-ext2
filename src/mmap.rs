// Copyright 2017 The ChromiumOS Authors
// Copyright 2026 citriqa
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The memory a file system region is built in: anonymous memory or a file (such as a memfd),
//! with files mapped read-only over parts of it once it is built. Outside crosvm, this takes the
//! place of the mappings of crosvm's `base` crate.

use std::io;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::ptr;

/// A read-write mapping, unmapped when dropped.
#[derive(Debug)]
pub struct MemoryMapping {
    addr: *mut u8,
    size: usize,
}

// SAFETY: the mapping is memory owned by the value; its users synchronise access to it.
unsafe impl Send for MemoryMapping {}
// SAFETY: as above.
unsafe impl Sync for MemoryMapping {}

impl MemoryMapping {
    /// Maps `size` bytes of anonymous shared memory, reserving no swap for it (most of a file
    /// system region stays untouched: file data is mapped over it).
    pub fn new_anonymous(size: usize) -> io::Result<Self> {
        Self::map(
            size,
            libc::MAP_SHARED | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
        )
    }

    /// Maps the first `size` bytes of `fd`, shared.
    pub fn from_fd(fd: impl AsFd, size: usize) -> io::Result<Self> {
        Self::map(size, libc::MAP_SHARED, fd.as_fd().as_raw_fd())
    }

    fn map(size: usize, flags: libc::c_int, fd: libc::c_int) -> io::Result<Self> {
        // SAFETY: a new mapping at an address the kernel chooses; the result is checked.
        let addr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                flags,
                fd,
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(MemoryMapping {
            addr: addr as *mut u8,
            size,
        })
    }

    /// The start of the mapping.
    pub fn as_ptr(&self) -> *mut u8 {
        self.addr
    }

    /// The size of the mapping in bytes.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Calls msync with MS_SYNC on the mapping.
    pub fn msync(&self) -> io::Result<()> {
        // SAFETY: the exact address and length of this mapping.
        let ret = unsafe { libc::msync(self.addr as *mut libc::c_void, self.size, libc::MS_SYNC) };
        if ret == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Maps `size` bytes of `fd` from `fd_offset` read-only over the mapping at `offset`.
    pub fn map_fd_read_only(
        &mut self,
        offset: usize,
        size: usize,
        fd: impl AsFd,
        fd_offset: u64,
    ) -> io::Result<()> {
        if offset.checked_add(size).is_none_or(|end| end > self.size) {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let fd_offset = libc::off_t::try_from(fd_offset)
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        // SAFETY: the range lies within this mapping, which `MAP_FIXED` replaces there; the
        // result is checked.
        let addr = unsafe {
            libc::mmap(
                self.addr.add(offset) as *mut libc::c_void,
                size,
                libc::PROT_READ,
                libc::MAP_SHARED | libc::MAP_FIXED,
                fd.as_fd().as_raw_fd(),
                fd_offset,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for MemoryMapping {
    fn drop(&mut self) {
        // SAFETY: the value owns this mapping, and nothing refers to it any more.
        unsafe { libc::munmap(self.addr as *mut libc::c_void, self.size) };
    }
}

/// A whole file mapped read-only, its pages in place: what a reader of it would otherwise copy
/// into memory of its own. Unmapped when dropped.
#[derive(Debug)]
pub(crate) struct FileMapping {
    addr: *const u8,
    size: usize,
}

// SAFETY: the mapping is read-only memory owned by the value.
unsafe impl Send for FileMapping {}
// SAFETY: as above.
unsafe impl Sync for FileMapping {}

impl FileMapping {
    /// Maps the `size` bytes of `fd`, which must not be empty.
    ///
    /// # Safety
    ///
    /// The file must keep its contents and size while the mapping exists: a change shows in the
    /// mapping, and a part cut off the file raises SIGBUS when read.
    pub(crate) unsafe fn new(fd: impl AsFd, size: usize) -> io::Result<Self> {
        // SAFETY: a new mapping at an address the kernel chooses; the result is checked.
        let addr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ,
                // Populated: the reader goes through all of it at once, so one call maps every
                // page instead of a fault for each few.
                libc::MAP_PRIVATE | libc::MAP_POPULATE,
                fd.as_fd().as_raw_fd(),
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(FileMapping {
            addr: addr as *const u8,
            size,
        })
    }

    /// The mapped bytes.
    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: `size` bytes mapped read-only at `addr` while `self` lives, unchanged as `new`
        // requires.
        unsafe { std::slice::from_raw_parts(self.addr, self.size) }
    }
}

impl Drop for FileMapping {
    fn drop(&mut self) {
        // SAFETY: the value owns this mapping, and nothing refers to it any more.
        unsafe { libc::munmap(self.addr as *mut libc::c_void, self.size) };
    }
}
