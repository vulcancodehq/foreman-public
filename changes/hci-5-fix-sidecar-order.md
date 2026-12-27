# fix(pane-bridge): eliminate backend call ordering race in dual-multiplexer tests

## What changed

The `foreman-pane-bridge` integration tests that show an agent in both `hc` and `herdr` wait for the calls of both backends, in any order.

## Why

Each backend runs on its own thread, so `herdr pane report-metadata` can be recorded before `hc run`. The tests stopped reading at the `herdr` call and then failed on Linux because `hc run` was missing.
