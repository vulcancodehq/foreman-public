# fix(workflow): keep planning revisions verifiable after squash merges

## What changed

Planning defaults to SHA-256 of the exact final specification bytes. Optional founder-requested Git revisions require locally evidenced reachability from the planning home's default branch and matching specification bytes. Existing matching Git manifests remain current. Publisher errors distinguish missing commits from missing specification paths and explain recovery without rewriting a manifest. Canonical skills and guided stages are synchronized.

## Why

Squash merges and branch pruning can remove planning commits. Ownership of [skills#89](https://github.com/vulcancodehq/skills/issues/89) is imported and its fix delivered by Foreman #342; the historical source issue remains untouched.

## Decisions

A synthetic repository commits the specification on a feature branch, squash-merges it, deletes the branch and prunes the commit. Its hash-based manifest still previews successfully; the missing Git revision returns the actionable error. Text assertions check the standalone and guided planning method. These checks do not run an agent through plan-release: the fixture writes the hash manifest directly, so evidence establishes the documented method and publisher behavior, not compliance by a planning session.
