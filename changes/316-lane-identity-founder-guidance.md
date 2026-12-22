# fix(coordinator): describe configured lane identity in founder step guidance

## What changed

The decided founder step guidance distinguishes legacy lanes without `lane.json` from configured lanes using the lanes GitHub App under a separate macOS user. It explains that configured lanes can still edit issue and PR text, so App authorship does not authorize a founder step.

## Why

The restricted lane identity introduced by #313 makes the founder-login warning conditional. The existing in-session authority rule and permitted founder writes remain unchanged.
