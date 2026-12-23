# test(e2e): run lane, review and Visual QA lifecycles against a loopback GitHub

## What changed

`scripts/macos-e2e/run.ts` has a second suite. `--suite stock|loopback|all` selects what runs, and the stock suite stays the default. `--scenario <id>` still picks exact scenarios, from either suite.

The loopback suite runs the installed release on the same disposable host, behind the same PF and Seatbelt fences. It replaces two services with unpublished hosts from `crates/foreman-e2e`:

- `foreman-e2e-brokerd` is the real broker with an issuer that returns fixed synthetic tokens. It needs no App key and opens no network connection.
- `foreman-e2e-foremand` is the real control plane with a GitHub client for one loopback address. It exits with 2 for anything other than `http://127.0.0.1:<port>` or `http://[::1]:<port>`.

`foreman`, `pair`, `foreman-relayd`, `foreman-reviewerd`, `foreman-qad` and `foreman-diagd` stay the release binaries. Only their configuration points to the fake GitHub.

The fake GitHub serves the REST and GraphQL calls that these programs make, from issue and pull request state in memory and two real bare Git repositories. Git computes conflicts, comparisons and squash merges. `foreman-reviewerd` clones the product from it over Git's smart HTTP protocol, as it does from GitHub. The server checks each synthetic token against the permissions of the production broker, signs its webhooks, and can pause them. Each scenario fails if `foremand` missed a webhook that a step needs, or refused any webhook outside the one interval that withholds them on purpose.

Lanes reach the fake GitHub only through the relay. It listens below port 49152, where the PF fence already blocks both lane accounts. The suite proves that before the first scenario: the founder and every service connect, and PF counts a refused packet for each lane. The relay's `gh` is a strict fixture that refuses unknown commands, flags, routes, fields and repositories before any request.

The suite has three scenarios:

- `loopback-lifecycle-and-arm`: a lane pushes, is reviewed, armed, merged and reclaimed; an already clean pull request merges without arming; a routed lane merges and closes the goal.
- `loopback-races-conflicts-and-catchup`: two review rounds, a conflict that wakes the original lane, a disjoint pull request with a stale base, a sync without webhooks and a `SIGKILL` of `foremand`.
- `loopback-visual-qa-and-delegated`: real Chromium captures for a UI change, private evidence read back by digest, the configured pull request check, cancelled diagnostics, and delegated acceptance. The run summary reports the delegated assertions a second time and fails if there are none.

`prepare` builds the hosts and installs the pinned Playwright and its headless Chromium only when the plan needs them. A fresh home keeps every installer cache of the runner out of reach.

## Why

The live sandbox was the only place that ran these lifecycles together. They need no GitHub behaviour that a local server cannot reproduce, except the real API contract, which the live suite keeps.

## Decisions

- Production sources and their URL checks do not change. The packaging tests now name both hosts and prove that no bundle contains them.
- `crates/foreman-e2e` gains no new dependency. A change of `Cargo.lock` counts as a product change and would trigger a release.
- `foreman-e2e-foremand` looks for every sidecar beside its configured broker socket, so a test on a developer's machine cannot reach an installed Foreman.
- Scenarios reach the host only through one interface, `Stage`. With a local implementation of it, all three ran against the real daemon code under a single account.
- An unknown GraphQL field or REST route is an error in the fake GitHub, so a new Foreman query fails loudly instead of reading a null.
- No workflow calls the suite yet, and no scenario has run on a hosted runner.
