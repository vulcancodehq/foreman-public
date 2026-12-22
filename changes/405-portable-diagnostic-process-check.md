# test(diagnostic): check diagnostic survivors portably on Linux

## What changed

The diagnostic timeout test reads process environments from `/proc` on Linux and
keeps `ps -E` on other platforms. It also confirms its own environment is readable
so the Linux survivor check cannot pass without inspecting process environments.

## Why

Linux procps rejects the macOS-only `ps -E` option, failing main CI after the
diagnostic tests were introduced. Production diagnostic behavior is unchanged.
