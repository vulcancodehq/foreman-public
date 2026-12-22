# Contract fixtures

Each `*.yml` file is a small tracker plus the exact lint findings it must produce. The fixtures serve two consumers:

- **foreman** runs them as its lint test suite (`test/fixtures.test.ts`);
- **the breakdown tool** can use `valid-*.yml` as examples of conforming output, and the rest as counter-examples.

## Format

```yaml
description: what this fixture exercises
config:
  | # text of .github/foreman.yml; omit the key when the repository has none
  contract: 2
  ...
snapshot: # a partial tracker snapshot (see src/snapshot.ts); defaults fill the rest
  issues:
    - number: 3
      type: Task
      labels: [area: app, priority: p2, spec: draft]
      body: |
        ## Goal
        ...
expect: # the exact multiset of findings; [] for a conforming tracker
  - { rule: section-missing, subject: "#3" }
```

## Defaults

| Field                   | Default                                                                                                                                    |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `formatVersion`         | `1`                                                                                                                                        |
| `repo`, `defaultBranch` | `fixture/repo`, `main`                                                                                                                     |
| `settings`              | auto-merge allowed; squash allowed                                                                                                         |
| `requiredChecks`        | `[check]`                                                                                                                                  |
| `issueTypes`            | Task, Bug, Feature, Epic                                                                                                                   |
| `labels`                | the full contract vocabulary for the config's `areas` (or `[app]` without a config), plus `labels_extra`; `labels_missing` removes entries |
| `milestones`            | `M1` (open)                                                                                                                                |
| `pinnedIssues`          | `[1]`                                                                                                                                      |
| issue fields            | `title: ""`, `body: ""`, `type: Task`, `labels: []`, `milestone: M1 (open)`, `parent: null`, `subIssues: []`, `blockedBy: []`              |
| `pullRequests`          | `[]`; PR fields default to `headRefName: feat/x`, `closingIssues: []`, `files: []`, `autoMerge: false`                                     |

`subIssues` and `blockedBy` entries may be given as bare numbers. Their state is then read from the fixture's own issues (open if listed, closed otherwise).
An object in `blockedBy` may add `repo: owner/name` with an explicit `state` for a blocker in another repository.
