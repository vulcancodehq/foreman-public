### Performance measurement

After an approved lane hands back with performance measurement notes, take and import the candidate measurement, then publish the current decision with `foreman measure refresh <repo> --pr <pr> --publish --json`. Preview `foreman rearm <repo> --pr <pr> --performance-measured --dry-run --json`, then run live when eligible. Do not reorder measurement, publication, and rearm.

When rearm refuses a CLEAN PR after refresh publication returned `success`, record `foreman founder-notice <repo> --cause pr-clean-disarmed --pr <pr> --head <head> --message '<notice>' --json` and send the notice only on `recorded`.

For post-merge confirmations, use `foreman measure ticket <repo> --issue <verification-issue> --obligation <id> --stage confirm --root-issue <issue> --pr <merged-pr> --deployed <sha> --dry-run --json`, then live, followed by `foreman measure claim <repo> <ticket-id> --dry-run --json` (then live) and `foreman measure import <repo> <ticket-id> --observation <path> --publish --json`. Follow `confirmation.next` (`rerun`, `wait`, `done`). Never file or close a verification issue or its Bug by hand.

The stage order is baseline, candidate, confirm. For a new baseline read, preview `foreman measure ticket <repo> --issue <issue> --obligation <id> --stage baseline --parameters <file> --dry-run --json`, then issue live. Candidate uses `--stage candidate --pr <pr>`. Claim with `foreman measure claim <repo> <ticket-id> --json` immediately before running the returned command, then import with `foreman measure import <repo> <ticket-id> --observation <path> --json`.

Do not treat an unclaimed observation as performance evidence. Never substitute a lane-written pass line, raw result, or PR-body digest for an imported claimed observation. An unticketed read by a session holding founder access cannot become evidence; preventing that read is judgement.
