# feat(design): declare design policy and designer role configuration

## What changed

Added optional repository design policy, a product reference in design issue blocks,
and three lint rules for Visual QA configuration and native product dependencies.
Pair resolves independent designer settings across its configuration layers, with
fable at medium as a joint default. Config explanation reports the role's sources;
doctor verifies the named design skill inside the lane account's installed plugin.

## Why

Design lanes need shared vocabulary before filing and launch routing are added.

## Decisions

Keep contract version 2 by preserving existing lint acceptance of arbitrary Pair
keys. Designer values are validated when that role is resolved, independently of
the implementer. Design artifacts live under the Visual QA scenario directory.
