# fix(pair): make wrapper help exit successfully

## What changed

Pair wrappers print usage to stdout and exit 0 for `--help`; push also accepts `-h` and handles help before other arguments. Invalid arguments retain exit status 2. Both host READMEs document help.

## Why

Exploratory help probes should succeed without reading Git state or calling GitHub, so they do not stop an implementer lane.
