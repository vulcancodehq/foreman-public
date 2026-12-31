# 0003 — Lane, reviewer and broker isolation

Status: **accepted** · Founder decisions D3 and D4, 2026-10-22

Sources:

- [#771](https://github.com/vulcancodehq/foreman/issues/771), especially founder decisions D3 and D4 dated 2026-10-22: the rationale and replacement PR-runner decision.
- Merged implementation: [#782](https://github.com/vulcancodehq/foreman/pull/782), `06f482d` (PR checks); [#785](https://github.com/vulcancodehq/foreman/pull/785), `34d3367` (broker); [#786](https://github.com/vulcancodehq/foreman/pull/786), `a2602f5` (delegated reviewer); [#787](https://github.com/vulcancodehq/foreman/pull/787), `f4b14d5` (relay redaction); [#788](https://github.com/vulcancodehq/foreman/pull/788), `62c064e` (serving-model check); [#789](https://github.com/vulcancodehq/foreman/pull/789), `d812fa9` (`lane.json` sections and issuer pin); [#790](https://github.com/vulcancodehq/foreman/pull/790), `4104c33` (doctor).
- [Isolation guide](../isolation.md), [setup step 12](../setup.md#12-lane-identity), [credential broker](../setup.md#credential-broker), [doctor](../commands.md#foreman-doctor), [Pair delegation](../../packages/pair/README.md#delegated-reviewer) and [model checks](../../packages/pair/README.md#reviewer-identity-and-model-checks), read at `4104c33`.

## 1. Question and limits

How can an implementer use a fallback provider while its independent reviewer keeps its own identity, model and authority, without making the lane a route to founder or reviewer credentials?

The incident of 2026-10-22 exposed a combined problem: a lane's provider environment could affect a reviewer process, and secrets stored in the lane account were readable by a fully compromised lane. The response needed independent reviewer configuration, brokered credentials, narrowly scoped lane tokens, a GitHub-enforced review gate, and probes for machine and organization drift. This record summarizes the design rather than reproducing incident transcripts or live identifiers. Machine setup and credential rotations remain founder work in [#778](https://github.com/vulcancodehq/foreman/issues/778); this document changes no behavior or setting.

## 2. What the code showed

Environment scrubbing inside the lane's process did not establish a separate identity. The launcher file was lane-readable and replaceable; a reviewer started by the lane still ran with that account's file access. A fallback route could change what a model alias meant, so selecting a familiar alias alone did not establish the served model. Moving a token to another environment variable would leave the same process able to read it.

A second exposure was independent of the model: branch-authored PR workflows could run on self-hosted hardware, and a lanes App with workflows permission could change those files. The recovery therefore needed both OS account separation and GitHub settings; neither a prompt instruction nor a reviewer approval alone could enforce the boundary. These observations motivate D3's account/broker split and D4's replacement runner decision in [#771](https://github.com/vulcancodehq/foreman/issues/771).

## 3. Chosen shape

The founder, lane, reviewer and broker are separate macOS accounts. The broker owns both App keys and the reviewer's `claude setup-token` credential but runs no model. Its fixed, argument-free sudo helper accepts a small stdin protocol, checks the caller from `SUDO_USER`, and limits token requests to an allowlisted repository and fixed permissions. Lane wrappers request fresh tokens rather than reading PEM files ([credential broker](../setup.md#credential-broker)).

The reviewer helper starts Pair `serve` under the reviewer account through `env -i`. Serving Pair maintains its own clone/state, reads only that user's reviewer configuration and builds each backend environment itself. It gets GitHub tokens and the model credential from the broker. Claude uses user settings only and strict MCP configuration, with `WebFetch` and `WebSearch` denied in that account. These application controls reduce prompt-injection exposure; private broker files provide the OS boundary ([reviewer setup](../setup.md#reviewer-isolation)).

Lane-side Pair forwards its seven review-lifecycle commands through the helper, including response text on stdin. Publication, attribution and merge planning stay in the lane. The lane-side caller need not be tamper-proof: skipping it cannot produce the reviewer App's required check. Serving-model metadata records the actual reported model and provider/source; a reported model list without a configured-model match fails the check rather than posting an approval ([Pair identity checks](../../packages/pair/README.md#reviewer-identity-and-model-checks)).

`lane.json` names the reviewer and broker accounts/helpers and the reviewer App issuer. Foreman forwards only reviewer delegation settings to Pair and no longer loads the reviewer OAuth token into the lane. Exact-value relay redaction protects founder-side stdout, reports and results against accidental disclosure of loaded lane credentials. GitHub's ruleset requires `Pair review` pinned to the reviewer App, with zero human approvals: the check, not the lane's assertion, gates review ([isolation guide](../isolation.md)).

D4 keeps PR checks on the existing self-hosted capacity while changing the trust source. PR-title and PR-body checks run on `pull_request_target` using the default branch's workflow and trusted scripts, without checking out the PR head. Runner groups must restrict execution to selected default-branch workflows, and the lanes App must lose workflows permission. Workflow changes become founder work ([CI profiles](../commands.md#foreman-ci-profile)).

> **Superseded in part, 2026-12-31:** [design record 0005](0005-autonomous-workflow-publication.md) lets autonomous modes on an opted-in host publish statically gated workflow changes through an optional `workflow_app`. The founder-only rule remains the default, and the lanes App still has no workflows permission.

Doctor probes secrets, sudo entries, helpers, token scope, runner groups, App workflows permission, the check issuer and PR runner triggers. Machine probes run through the existing founder-to-lane boundary; organization reads use the founder's `gh` login. Missing scopes or failed reads give uncertainty, never assumed success. With a broker configured, the existing lane-credential check reads installation metadata through that login rather than requiring a now-protected PEM ([#779](https://github.com/vulcancodehq/foreman/issues/779), coordinator decision D2, 2026-10-23).

## 4. Alternatives rejected

D3 and D4 in [#771](https://github.com/vulcancodehq/foreman/issues/771) settle these choices:

| Alternative                                                                       | Reason for rejection                                                                                                                                                                                       |
| --------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| One account both holds secrets and runs the reviewer model                        | A prompt-injected PR could make the reviewer read files and attempt exfiltration. Application denials reduce exposure but do not replace a separate secret-holding account that runs no model.             |
| Root-owned helper executed by the lane as root                                    | A helper bug would become root compromise. The fixed helpers run as standard broker/reviewer users instead.                                                                                                |
| A launchd daemon and socket                                                       | Adds lifecycle and transport machinery when sudo already supplies caller identity and a fixed-command boundary.                                                                                            |
| Run reviews from the coordinator or Foreman, then deliver findings through notify | Couples the supervisor to Pair's review lifecycle and creates another delivery path; Pair already owns review, response and discussion. Founder-side reviews were a rollout bridge, not the target design. |
| Pass the reviewer token under another environment variable name                   | Renaming does not stop a process in the same account reading the credential or its files.                                                                                                                  |
| Hosted runners for PR checks                                                      | D4 replaces this part of D3 to retain the cost benefit of the existing self-hosted capacity as more projects arrive. Trusted default-branch workflows plus runner restrictions are the chosen control.     |
| A second runner group for PR workflows                                            | Still executes branch-authored workflows on founder hardware; separating the group does not remove that authority.                                                                                         |

## 5. Decisions on open points

Installation tokens are minted per GitHub/Git call and do not pass through boundary credential loading. D3 therefore allows one fixed-format installation-token redaction rule in addition to exact loaded-value matching. Redaction runs on complete lines before relay frame splitting. The rule is a bounded format exception, not a general secret detector (redactor (`src/lanes/redact.ts`), boundary (`src/lanes/boundary.ts`)).

Repository scope is enforced by the broker allowlist plus the token request's single repository and permission set. It is not a per-issue grant; a lane can request another repository if the broker allowlists it. Per-issue grants were deferred as an extension rather than added to this recovery.

The rollout puts the workflow trust change and runner restriction first, then the broker, delegated reviewer, boundary changes and doctor work. A fixed broker protocol lets implementation work proceed independently. Credential rotations and a real delegated review are founder acceptance work; merged code and injected tests alone do not establish that the machine is ready ([#778](https://github.com/vulcancodehq/foreman/issues/778)).

## 6. Consequences and residual risks

The design adds two standard accounts, two protected helpers and separate configuration while preserving the lane's Pair commands. The broker becomes a small privileged credential service whose protocol and fixed permissions are security-critical. Doctor makes drift visible but does not repair machine or GitHub settings.

The reviewer still reads adversarial PR content and receives a model credential at runtime. A malicious or mistaken verdict can merge because there are zero human approvals. The lane can read its own model and signing credentials and has unfiltered network access. Redaction does not prevent transformed-secret exfiltration. Runner-workload isolation and release-App bypass remain outside the guarantees established here; the release key's location is a founder item, not an asserted fact. The [guide's residual risks](../isolation.md#residual-risks) distinguishes controls from unverified live behavior.

## 7. Future work

A container lane backend is future work only: [#781](https://github.com/vulcancodehq/foreman/issues/781) tracks research and [#784](https://github.com/vulcancodehq/foreman/issues/784) the spike. This record selects no container design. Per-issue broker grants and network egress controls would require separate scope and decisions.
