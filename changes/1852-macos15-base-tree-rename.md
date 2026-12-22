# fix(git): seal base-tree root after renameat for macOS 15 APFS

## What changed

Base-tree publication seals descendants before renaming the staging directory and then seals the published root to `0555` through its open directory descriptor.

## Why

macOS 15 APFS can return `EACCES` from `renameat` when the source directory lacks owner write permission.
