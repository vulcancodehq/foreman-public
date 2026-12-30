# chore(pair): delete retired runner schemas

## What changed

Pair no longer packages `skills/discussion.schema.json`, `skills/findings.schema.json` and `skills/verification.schema.json`. The provenance inventory, READMEs and distribution test no longer list them.

## Why

The schemas belonged to the retired Node.js runner. `foreman-reviewerd` builds in its own output schemas, so nothing read these files.
