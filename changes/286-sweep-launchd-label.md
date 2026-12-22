# docs(sweep): use the dev.vulcancode launchd label and document stopping the agent

## What changed

The sweep launchd example uses `dev.vulcancode` consistently in the plist path, Label and bootstrap command. The section documents stopping, disabling, enabling and removing the agent, with a status check before stopping.

## Why

The reverse-domain label matches vulcancode.dev. Stopping during a dispatch leaves an interrupted run with unknown cost, which consumes the weekly cap for seven days under the existing cost rule.
