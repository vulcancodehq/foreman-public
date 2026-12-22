# test(init): remove the skill symlink with unlinkSync so the test passes on macOS

## What changed

Remove the test's skill symlink with `unlinkSync`, leaving its existing assertions and order intact.

## Why

On macOS with Node 24.12.0, `rmSync` throws `ERR_FS_EISDIR` for this symlink to a directory. `unlinkSync` removes the symlink itself.
