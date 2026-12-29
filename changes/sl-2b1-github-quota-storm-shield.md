# fix(ingress): add GitHub quota storm shield and unified background dequeue deadline

## What changed

- A primary or secondary GitHub rate limit now ends a catch-up sync at once, including relation hydration. The remaining requests are not sent, and stored relations stay as they were.
- The limit's reset time pauses background catch-up for every repository, whatever makes it due: staleness, a clock jump, an owed recovery or a queued retry. Queued and owed work stays and runs once the quota resets.
- Commands do not wait for startup syncs during the pause.
- Catch-up reads use background priority. Reads that a webhook or Visual QA waits for keep foreground priority.
- An unchanged default-branch head has its checks read again after five minutes, or sooner for a recovery, instead of on every sync.

## Why

An exhausted quota made every repository repeat a full sync that could not succeed. These storms also spent the quota reserved for lanes and merges.

## Decisions

- One pause covers all repositories, because repositories of one installation or token share a quota. With several installations, one exhausted quota also delays background catch-up for the others. Webhooks and commands are unaffected.
- The pause is held in memory. After a restart, the first sync finds the limit again.
