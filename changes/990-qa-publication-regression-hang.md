# fix(pair): prevent the concurrent QA publication regression from hanging

## What changed

Race the concurrent publication's fetch gate against the first invocation's result, reporting its status and stderr when publication settles early. Always release and await that invocation during cleanup. Cover a failed publication that never reaches the gate.

Give the synthetic publication lab an explicit empty environment and refuse unexpected host QA transport. Concurrent publication still creates exactly one comment and one approval.

## Why

The lab inherited the implementer lane's QA launcher and delegated publication to the host helper. Its refusal left the fetch gate unresolved until the required suite timed out.

## Decisions

Keep the fix in the test lab. Production publication behavior and policy are unchanged, and coordination uses promises without sleeps, deadlines or retries.
