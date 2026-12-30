# fix(foremand): isolate launch checkouts from inherited Git state

## What changed

When `foremand` sets up a workspace checkout as its own account, Git no longer sees inherited `GIT_*` variables or the user's global configuration, and repository hooks do not run.

## Why

An inherited `GIT_DIR` or `GIT_WORK_TREE` could redirect the setup to another repository, and an inherited template directory could install and run hooks in the new checkout.
