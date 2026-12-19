// Copyright 2024 The ChromiumOS Authors
// Copyright 2026 citriqa
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Builds a prebuilt layout of a directory, from which a VMM presents the directory to its guest as
//! an ext2 file system (see `ext2::Layout`).

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsString;
    use std::path::Path;
    use std::path::PathBuf;

    use anyhow::bail;
    use anyhow::Context;
    use argh::FromArgs;

    #[derive(FromArgs)]
    /// Build a prebuilt ext2 layout of a directory, reproducibly: entries in name order, every
    /// inode owned by --uid and --gid with all times set to --time, and the given UUID.
    struct Args {
        /// directory whose contents become the file system's root (the PATH of crosvm's
        /// --pmem-ext2)
        #[argh(option)]
        root: PathBuf,

        /// file listing the entries of --root to include, one absolute path directly below
        /// --root per line; without it, all entries are included
        #[argh(option)]
        entries_from: Option<PathBuf>,

        /// size of the memory region in bytes
        #[argh(option)]
        size: u32,

        /// number of blocks per group (default: 4096, as crosvm's --pmem-ext2)
        #[argh(option, default = "4096")]
        blocks_per_group: u32,

        /// number of inodes per group (default: 1024, as crosvm's --pmem-ext2)
        #[argh(option, default = "1024")]
        inodes_per_group: u32,

        /// owner of every inode (default: 0)
        #[argh(option, default = "0")]
        uid: u32,

        /// group of every inode (default: 0)
        #[argh(option, default = "0")]
        gid: u32,

        /// time of every inode, in seconds since the epoch (default: 0)
        #[argh(option, default = "0")]
        time: u32,

        /// file system UUID as 32 hex digits (default: all zeros)
        #[argh(option)]
        uuid: Option<String>,

        /// directory to write the layout to; created, must not exist
        #[argh(option)]
        output: PathBuf,
    }

    fn read_entries(root: &Path, list: &Path) -> anyhow::Result<Vec<OsString>> {
        let text = std::fs::read_to_string(list).with_context(|| format!("failed to read {list:?}"))?;
        let mut names = Vec::new();
        for line in text.lines().filter(|l| !l.is_empty()) {
            let path = Path::new(line);
            if path.parent() != Some(root) {
                bail!("{line:?} in {list:?} is not an entry of {root:?}");
            }
            names.push(path.file_name().context("entry without a name")?.to_os_string());
        }
        Ok(names)
    }

    fn parse_uuid(s: &str) -> anyhow::Result<[u8; 16]> {
        if s.len() != 32 {
            bail!("UUID {s:?} is not 32 hex digits");
        }
        let mut uuid = [0u8; 16];
        for (i, b) in uuid.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16)
                .with_context(|| format!("UUID {s:?} is not 32 hex digits"))?;
        }
        Ok(uuid)
    }

    pub fn main() -> anyhow::Result<()> {
        let args: Args = argh::from_env();
        let root_entries = args
            .entries_from
            .as_deref()
            .map(|list| read_entries(&args.root, list))
            .transpose()?;
        let uuid = args.uuid.as_deref().map(parse_uuid).transpose()?.unwrap_or_default();
        let builder = ext2::Builder {
            blocks_per_group: args.blocks_per_group,
            inodes_per_group: args.inodes_per_group,
            size: args.size,
            root_dir: Some(args.root.clone()),
            root_entries,
            reproducible: Some(ext2::ReproducibleMetadata {
                uid: args.uid,
                gid: args.gid,
                time: args.time,
                uuid,
            }),
        };
        let region = builder.allocate_memory()?.build_mmap_info()?;
        std::fs::create_dir(&args.output)
            .with_context(|| format!("failed to create {:?}", args.output))?;
        let layout = region.write_layout(&args.output)?;
        let metadata = layout
            .mappings
            .iter()
            .filter(|m| m.source == ext2::LayoutSource::Metadata)
            .count();
        println!(
            "{:?}: region {} bytes, {} mappings ({} of metadata)",
            args.output,
            layout.size,
            layout.mappings.len(),
            metadata
        );
        Ok(())
    }
}

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    linux::main()?;

    #[cfg(not(target_os = "linux"))]
    println!("Not supported on non-Linux platforms");

    Ok(())
}
