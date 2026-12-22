# fix(workspace): pass scoped safe.directory when fetching bare mirror

## What changed

Workspace checkout writes the validated canonical mirror path to a private `0600`
Git config file. Both the heads fetch and the fallback fetch by commit SHA pass
the file as `GIT_CONFIG_GLOBAL`. Checkout removes the file when it finishes.

## Why

Restricted lanes fetch from founder-owned mirrors using isolated Git
configuration. The local `git-upload-pack` child inherits the file and uses its
`safe.directory` entry for Git's ownership check.
