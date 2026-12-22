# feat(lint): warn about visual acceptance that cannot certify coverage

## What changed

Lint warns about scenario checks without full-viewport screenshots, reference PNG sizes that differ from the scaled viewport, and readable references without a PNG header. Snapshot evidence adds optional image dimensions and full-viewport check ids.

## Why

Regional captures and cropped references cannot certify visual coverage. Reporting them during lint surfaces unusable acceptance before a PR depends on it. Older snapshots remain valid and warnings preserve lint success.
