// Copyright 2024 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! This crate provides a logic for creating an ext2 filesystem on memory.

#![cfg(any(target_os = "android", target_os = "linux"))]
#![deny(missing_docs)]

mod arena;
mod bitmap;
mod blockgroup;
mod builder;
mod fs;
mod inode;
mod layout;
mod mmap;
mod superblock;
mod xattr;

pub use blockgroup::BLOCK_SIZE;
pub use builder::Builder;
pub use builder::ReproducibleMetadata;
pub use layout::Layout;
pub use layout::LayoutMapping;
pub use layout::LayoutPath;
pub use layout::LayoutSource;
pub use layout::MAPPINGS_FILE;
pub use layout::METADATA_FILE;
pub use mmap::MemoryMapping;
pub use xattr::dump_xattrs;
pub use xattr::set_xattr;
