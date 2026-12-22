# fix(pair): refuse role models the config schema excludes

## What changed

`pair config` refuses a model that the config schema excludes for that role, such as `claude-fable-5-2` for the designer, and lists the allowed models. The allowed models come from the schema's per-role lists.

## Why

Pair saved such a model and then rejected it when a design lane read the configuration.
