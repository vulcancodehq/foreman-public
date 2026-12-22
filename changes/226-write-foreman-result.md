# fix(lanes): tell lanes to write the $FOREMAN_RESULT result file

## What changed

Launch and resume prompts now give lanes one shared instruction to write the contract result file. `foreman lanes` reports the current attempt's result for stopped lanes in human and JSON output.

## Why

The result path was set in the lane environment but never mentioned in the prompt, so lanes commonly exited without the file.

## Decisions

Running lanes show `result: null` in JSON and no result suffix in human output because their result is not expected yet.
