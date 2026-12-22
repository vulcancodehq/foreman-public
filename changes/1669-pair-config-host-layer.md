# fix(pair): keep the pair config test independent of the host's system layer

## What changed

Debug builds of `pair` read the system config layer from `PAIR_TEST_SYSTEM_CONFIG` when it is set, and accept a file there that the current user owns. Release builds compile the override out and read only the root-owned `/etc/pair/config.json`. The `pair` local-helper integration tests point every run at a missing system layer. The config test adds a case where a system layer's `implementer_effort` refuses an incompatible `pair config set`.

## Why

`pair_config_show_get_set_unset_atomic_0600_and_rejections` read the host's `/etc/pair/config.json`. On a Mac whose file sets `implementer_effort: xhigh`, the test's valid `set implementer_model=gemini-4-carbon` was refused. So `cargo test --workspace` failed on that Mac and passed in CI.

## Decisions

- Only `debug_assertions` builds compile the override, so no account can redirect a released binary.
- Under the override the file can be owned by the current user, because a test cannot create a root-owned file. This lets the test check that `pair config set` validates against the system layer.
