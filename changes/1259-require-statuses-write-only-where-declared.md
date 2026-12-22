# fix(doctor): require lane statuses write only where declared

## What changed

Add `lanes.commit_statuses`, defaulting to false. Doctor requires statuses write only when declared, and explains when the permission is not required. Unavailable configuration keeps the existing requirement.

## Why

Repositories whose lanes never post commit statuses should pass the scope check without an unnecessary permission grant.

## Decisions

Keep contract version 2: the key is optional and all previously conforming configurations remain valid. Repositories whose lanes post commit statuses must declare `lanes.commit_statuses: true`; updating other repositories remains a human step.
