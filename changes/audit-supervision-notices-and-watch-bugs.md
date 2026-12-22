# fix(supervision): correct notice and watch behavior

## What changed

Pull closure and successful lane activation acknowledge the notices they resolve. Founder notice recording saves the notice and its watch event in one transaction.

Sidecar observation polls recover after late startup and skip malformed entries. Lane exit events prefer the attempt's pull request. The lane monitor detects stalls with resident children, excludes sub-minute duration samples, and uses indexes for watch queries. Queued launches stay pending during host pressure.

Refine refresh declares missing default-branch design scenarios on in-flight products. Scenario declarations and hold decisions update a matching specification digest.

## Why

These fixes keep supervision records aligned with current lane and pull request activity, and let coordinators make routine tracker edits without reopening completed refinement.
