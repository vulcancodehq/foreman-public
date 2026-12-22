# fix(coordinator): run read-only git from the checkout

## What changed

The coordinator skill now directs read-only git calls to run from its checkout without `-C`. The skill test guards that rule and rejects other prescribed `git -C` calls.

## Why

The coordinator's built-in read-only git commands run in the checkout, while its allow-list permits `-C` only for the exact fetch command.
