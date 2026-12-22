# test(distribution): remove skill-link fixtures without following symlinks on macOS

## What changed

Remove skill-link fixtures with `unlinkSync` and use recursive removal only for the real directory fixture. Preserve every operator-owned-file assertion and its order.

## Why

On macOS with Node 24.12.0, `rmSync` throws `ERR_FS_EISDIR` for a symlink to a directory. Unlinking removes the link itself, including the foreign link that targets the test sandbox.
