# fix(contract): match the remaining command schemas to v2 output

## What changed

The `stop`, `retire`, `rearm`, `disarm`, `capacity` and `capacity-clear` definitions in `command-results.schema.json` describe the JSON the commands emit. `notify` accepts only its two v2 shapes. The v1 definitions that nothing else used are gone, and `OUTPUT_FORMAT_VERSION` is `2`.

The visual assessment page says that `visual_qa.incremental_rounds` is deprecated and ignored.

## Why

These schemas still described version 1 results, so they rejected valid `output:2` JSON. The page described a setting that Foreman ignores as if it worked.
