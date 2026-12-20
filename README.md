# ext2

This crate provides utilities to create ext2 file system on memory or a file.

`examples/mkfs.rs` shows how to use this library. This program is our alternative to `mkfs.ext2`
that create an ext2 file system on a file and useful for debugging this ext2 itself with existing
utilities in `e2fsprogs` such as `fsck` and `dumpe2fs`.

```console
$ cargo run --release --example mkfs -- --path disk.img
Create disk.img
$ dumpe2fs disk.img
dumpe2fs 1.47.0 (5-Feb-2023)
Filesystem volume name:   <none>
Last mounted on:          <not available>
Filesystem UUID:          c6e49d8f-106f-4472-b0e8-6babcc3fa496
Filesystem magic number:  0xEF53
...
```

`examples/mklayout.rs` builds a prebuilt layout of a directory (`src/layout.rs`): the file
system's metadata and the list of files to map into the region, written once so that a VMM can
map them at every start instead of walking the directory.

## Origin

This is crosvm's `ext2` crate, taken out of crosvm with its history (crosvm's `ext2/` directory)
so that VMMs other than crosvm can use it, with prebuilt layouts on top. It does not depend on
crosvm's `base` crate (`src/mmap.rs` provides the mappings). It keeps crosvm's layout format, so
that either reads the layouts of the other, and the crate's structure, so that changes apply both
ways; its interface differs where VMMs need it to (`Layout::map`, `Layout::open`).

The integration tests run `e2fsck` and `debugfs` from `/usr/sbin`, and `test_mkfs_xattr` needs
passwordless sudo. A change to crosvm's `ext2/` applies here with the leading `a/ext2/`
stripped:

```sh
git -C <crosvm> format-patch --stdout <range> -- ext2 | git am -p2
```
