# feat(investigate): carry approved RFC scope through check-in and filing

## What changed

RFCs include a Filing table with the metadata and native dependencies of every issue they would create. Verifiers report public-mirror hygiene and option coverage in every round. The Founder Handoff offers three scopes: choices only, RFC PR only, or the full bundle.

The RFC check-in settles the selected options in one place, runs the repository's own formatter, and compares the committed text before every push. It opens `foreman-issue` or `foreman-file` itself on every host, and those skills accept the approved closing issue, single issue or Epic without asking again. `foreman routes` discloses these writes.

## Why

After approving an RFC, the founder still had to authorize the closing issue, approve formatter-only changes and start filing by hand. Conditional decision text could also reach the committed RFC.

## Decisions

Agreement that names no scope means choices only. The founder still merges the RFC PR, and filing resumes after the merged text is verified. Payload previews, dry runs and safety stops are unchanged.
