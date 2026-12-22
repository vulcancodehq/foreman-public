# fix(cli): flush piped output before exiting

## What changed

The CLI sets its exit status and lets Node flush stdout and stderr before exiting.
Offline tests cover piped JSON larger than 128 KiB and exit statuses 0, 1 and 2.

## Why

Forcing an exit truncated large asynchronous pipe writes on macOS, leaving
coordinators and scripts with incomplete JSON.
