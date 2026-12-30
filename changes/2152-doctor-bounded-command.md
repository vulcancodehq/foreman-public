# fix(cli): retain doctor output when a descendant holds pipes open

## What changed

`foreman doctor` and `foreman upgrade` now run their bounded commands through `foreman_ipc::cmd::run_command_bounded`. Output already read is returned with the exit status when a descendant keeps stdout or stderr open after the command exits. The sanitized environment, timeout error and 256 KiB cap for each stream are unchanged.

## Why

The previous reader threads discarded all captured output when a pipe stayed open for more than 500 ms after exit, so a successful command could appear to have printed nothing.

## Decisions

- A zero timeout now fails without starting the command, and a pipe read error is returned instead of ignored. Both follow the shared helper.
