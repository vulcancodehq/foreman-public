# Visual QA scenario declarations

Pair's version 1 scenario declaration pins the inputs for historical visual QA. It is an input contract for the pilot: an operator supplies reviewed references and explicit acceptance criteria; the replay runner can compare a pinned implementation with those inputs. Foreman reaches Pair through the executable and JSON boundary, never by importing Pair code.

```sh
pair qa-scenario validate scenario.json
pair qa-scenario validate scenario.json --json
pair qa-scenario --help
```

`pair qa-scenario` provides only `validate`; its preview is the same read-only operation. Historical execution runs inside `foreman-diagd` ([replay](#historical-replay)). It does not check out a commit, launch an app, execute a recipe, resolve a GitHub revision, access the network or write files. It reads the declaration and, after structural validation, its one reference file. The validator has no run or publish command.

Exit 0 means valid, 1 means findings or refusal (including malformed JSON or an unavailable reference), and 2 means usage or runtime failure such as an unreadable declaration. Findings go to stdout; usage/runtime diagnostics go to stderr. `--help` and `-h` exit 0.

The [schema](../../packages/pair/qa-scenario.schema.json) is the serialized interface, also advertised as `qa-scenario` in Pair's `interfaces.provides`. All declaration objects reject unknown properties. Required strings must contain a non-whitespace character.

| Field                                                           | Meaning                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| --------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `version`                                                       | Required integer `1`.                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `repository`                                                    | Required GitHub `owner/name`; no URL or credentials.                                                                                                                                                                                                                                                                                                                                                                                                             |
| `implementation.commit`                                         | Required full lowercase 40-character hexadecimal commit SHA. The validator checks its shape, not remote existence.                                                                                                                                                                                                                                                                                                                                               |
| `reference.kind`                                                | Required `approved_design` or `accepted_regression_baseline`.                                                                                                                                                                                                                                                                                                                                                                                                    |
| `reference.revision`                                            | Required reviewed reference revision identifier.                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `reference.sha256`                                              | Required lowercase 64-character hexadecimal digest of the exact reference bytes.                                                                                                                                                                                                                                                                                                                                                                                 |
| `reference.path`                                                | Relative path to a regular file beneath the declaration directory through real directory entries. Absolute paths, parent traversal and symlinked path components are refused, including symlinks that resolve inside the directory.                                                                                                                                                                                                                              |
| `reference.scope`                                               | Optional enum `viewport`: the approved reference covers only the declared viewport. Supporting scroll, region and click captures may supplement full-viewport coverage without making it partial; supporting captures alone cannot certify coverage. Absent keeps the existing coverage rule.                                                                                                                                                                    |
| `reference.unavailable`, `reference.reason`                     | Alternative to `path`: literal `true` and a nonempty reason. This is a valid declaration of absence but always refuses review. Never combine these with `path`.                                                                                                                                                                                                                                                                                                  |
| `state.scenario`, `state.id`                                    | Required scenario and application state identifiers.                                                                                                                                                                                                                                                                                                                                                                                                             |
| `viewport.width`, `viewport.height`, `viewport.scale`           | Web dimensions in positive integer CSS pixels and a positive numeric scale. All three are required when `viewport` is present.                                                                                                                                                                                                                                                                                                                                   |
| `native.platform`, `native.device_profile`, `native.os_version` | Separate native profile: `ios` or `android`, device profile identifier and OS version. At least one of `viewport` or `native` is required; both may be recorded. Native profiles do not imply web actions.                                                                                                                                                                                                                                                       |
| `fixture.identity`                                              | Required pinned fixture identity, never fixture contents or production data.                                                                                                                                                                                                                                                                                                                                                                                     |
| `recipe.reference`, `recipe.revision`                           | Required `<recipe-dir>#<check-id>` and either a full lowercase 40-character commit SHA or the self-pin `declaration`. Directory syntax follows [contract §6.2](../../contract/CONTRACT.md#62-the-foreman-block): repository relative, no whitespace, `#`, `.` or `..` segments; check id is lowercase kebab-case. The validator neither resolves nor executes the recipe.                                                                                        |
| `acceptance.details`                                            | Required nonempty array of explicit acceptance details.                                                                                                                                                                                                                                                                                                                                                                                                          |
| `acceptance.accepted_differences`                               | Required array of `{id, reason, owner?}` objects. An approved design may have no accepted differences. A regression baseline requires at least one entry with a reason recording what was accepted. `owner` is optional and has the form `#<n>`, naming an issue in the scenario's repository whose work owns the departure.                                                                                                                                     |
| `acceptance.data_bound`                                         | Optional array of `{id, kind, where, values?}` declarations. `id` and `where` are nonempty strings; `where` names the detail and element, not coordinates. `kind` is one of `tint`, `unknown_value`, `number`, `date`, `seeded_text` or `count`. Optional `values` is a nonempty array of nonempty strings. No additional entry properties are allowed. Duplicate ids are valid declarations but receive no value tolerance: an id must match exactly one entry. |
| `evaluator.key_digest`, `evaluator.key_ref`                     | Optional top-level evaluator metadata, with both required if present: SHA-256 and an opaque private key name. Never inline the key.                                                                                                                                                                                                                                                                                                                              |

`acceptance.collections` optionally binds repeated UI members to a synthetic record. Each closed entry has nonempty `id`, `where`, `record`, `source` and `measurement` strings and optional boolean `ordered` (default false). For example: `{id: "incident-reasons", where: "detail 2, reason chips", record: "incident 2608", source: "incident.2608.reasons", measurement: "reason-chips", ordered: false}`. The named measurement belongs to the selected recipe check and uses `property: "texts"` with a reviewed selector scoped to that record. Its capture returns every matched element's ordered `innerText`, including duplicate and empty strings, with at most 64 matches; more matches refuse capture. Reviewers request names only, never selectors. Include the measurement and a full-viewport screenshot of the same state in the check's captures.

Foreman reads `design.seed_export` only at the trusted default-branch head. A version-1 export represents the collection with `incident.2608.reasons.count` and contiguous `.0`, `.1`, … scalar display values. Count is an integer from 0 to 64; zero represents an empty collection. Foreman removes author-written `expected` and adds `{digest, members}` to the in-memory collection only from that export. The digest covers the export bytes; members are strings (numbers and booleans use their string representation). Missing or invalid exports, missing members or inconsistent counts leave the binding unresolved. Transient export read errors refuse validation with `bytes_unavailable` and hold replay with `replay seed export unavailable`; they do not produce an unresolved review identity. This trusted material participates in the review identity and is carried identically into replay and assessment. Never put `expected` in an authored declaration. Deploy the updated Pair schema, replay and assessor together before using collections; older schemas refuse the field and the new measurement property.

Distinguish literal copy (ordinary acceptance), scalar data (`data_bound`), variable-length collections (`collections`) and rule-derived UI states (ordinary visual acceptance). Collections authorize membership comparison against the trusted record, never a status, semantic tone, cause styling or layout change. Omitting collections preserves existing declaration and review identity behavior. See [assessment routing](visual-assessment.md#evidence-and-verdicts) for comparison and evidence limits.

Use `data_bound` for content whose observed value may legitimately vary, such as `{id: "unread", kind: "count", where: "detail 1, trailing badge", values: ["0", "1", "2"]}` or an owner avatar with `kind: "tint"` and no value restriction. The assessor still judges type, colour role, alignment, truncation and unknown value treatment against the reference. Rule-derived states, such as an association chip, must not be declared data bound; a wrong state remains a defect. Undeclared copy and data retain the existing rules. See [assessment routing](visual-assessment.md#evidence-and-verdicts) for the deterministic tolerance checks. Adding a declaration changes the review identity; omitting the field preserves it. Deploy the updated Pair to the QA runner before declaring this field: older closed schemas refuse it.

Accepted differences can also come from the PR's linked issue. Foreman reads `### Decision` sections and `## Choices made` bullets that the Foreman App introduced and that remain unchanged, and appends each as an accepted difference whose id starts `decision:<owner/repo>#<issue>:`. It does this in memory before validation and replay, so the `review_id` covers the decision set; the entry is never written to the scenario file in the repository. The reason names the decision text and links the issue anchor. Untrusted, malformed or superseded decisions add nothing, so a declaration without them behaves as before.

Explicit Decisions are selected before Choices, ordered by issue number and numeric Decision id; Choices follow in issue and ordinal order. Whole entries and their source links share the existing 32-entry and 16 KiB reason budgets per issue and in total. Choices that do not fit are reported as omitted, and later smaller Choices can still fit. Decisions alone exceeding a limit hold assessment with `decisions_over_budget` instead of silently losing acceptance. Optional attestation selection advice names applied ids, omitted Choices, budget use and unavailable provenance; it does not change scenario files. See [Acceptance selection](visual-assessment.md#acceptance-selection) for the reason and field formats.

An accepted difference authored in the scenario may carry an optional `owner` of the form `#<n>`, naming an issue in the same repository whose work owns the departure. Foreman reads the owner's state from its snapshot: while the issue is open the entry stays in the declaration with its `owner`, so the reviewer sees it and `review_id` covers it; once the issue closes Foreman removes the entry before validation and replay. The remaining declaration and `review_id` then match a declaration without that entry, and validation reports `owner_closed@<pointer>` naming the removed entry, while still validating. A closed owner therefore never demands an acceptance-only PR and cannot leave a stale exemption in place. Cross-repository owners are unsupported, and the validator checks only the `#<n>` shape. A Pair release without the field refuses the declaration instead of ignoring the owner, so install that release before adding an `owner` entry. Adding or removing an `owner` entry is still an edit under the scenario directory, so it marks the obligation `acceptance_changed` under #988 like any other accepted-difference edit; it is recorded once and expires without a later edit.

An approved design expresses intended design. An accepted implementation regression baseline records an implementation deliberately accepted for future comparison; it is not automatically an approved design. Changing the kind changes the review identity. Both use the same revision/digest/file envelope; baseline-only or design-only extra fields are unsupported. A baseline must record an accepted-difference entry and its reason even if that entry describes the deliberate acceptance of the current rendering.

Every field outside `evaluator` is QA-visible. The validator rejects `evaluator`, `key_ref`, `key_digest` and `answer_key` fields outside the top-level evaluator object, unknown evaluator fields, and QA-visible values matching `key_digest`. For strings, the digest covers UTF-8 bytes; for objects and arrays, it covers canonical JSON as defined below. It does not read the private key, discover paraphrases or detect a key embedded in longer prose: keep private answer keys outside QA inputs. Even refusal output contains only paths and corrective messages, never declaration values or answer keys.

With `--json`, stdout is one object:

```text
{version: 1, ok: boolean, findings: [{code, path, message}], review_id?: string}
```

`path` is a JSON Pointer, with the empty string meaning the declaration root. Findings sort by path, then code. Stable codes are `required`, `unknown_field`, `invalid_type`, `invalid_value`, `invalid_format`, `inconsistent_fields`, `invalid_json`, `reference_unavailable`, `reference_path`, `reference_digest_mismatch`, `evaluator_field`, `evaluator_content` and `unverifiable_detail`. Messages tell the operator which input to supply or correct. A refused declaration has no `review_id`.

On success, `review_id` is a lowercase SHA-256 over canonical JSON of the repository, implementation commit, reference kind/revision/digest and optional scope, state, viewport/native, fixture, recipe and acceptance. Canonicalization recursively sorts object keys using JavaScript's default string sort, preserves array order and uses `JSON.stringify` without whitespace. The top-level `version`, `evaluator` and local `reference.path` are excluded. Relocating the same reference or changing evaluator metadata preserves identity; changing reference bytes and their digest, acceptance details or an accepted difference creates a new identity. The replay manifest records this identity.

### Details the replay can decide

A scenario's `acceptance.details` must be decidable from the evidence one replay round captures. Validation refuses a detail that names a viewport width other than the scenario's declared `viewport.width`, and a detail that depends on machine or environment state the replay cannot capture: installed or missing fonts, fallback fonts, offline or network conditions, and macOS, Windows or Linux as a machine. Each refused detail gets one `unverifiable_detail` finding at `/acceptance/details/<index>` whose message quotes the detail and names the cause. The patterns are deliberately narrow; reword a false positive so the detail matches the round's evidence. A detail that names only the declared width, names no width, or cites the `rendered-fonts` measurement for a font phrase is accepted. A scenario that declares no viewport width is not checked for widths.

```jsonc
// Refused: the scenario declares an 800 px viewport.
{ "details": ["At 1440 px the bar fills the width."] }

// Accepted: the detail names the declared width.
{ "details": ["At 800 px the bar fills the width."] }
```

```jsonc
// Refused: a screenshot cannot show which fonts are installed.
{ "details": ["Render without Inter installed."] }

// Accepted: the same detail cites the rendered-fonts measurement.
{ "details": ["Render without Inter installed; cite rendered-fonts."] }
```

### Trusted plan identities

With a trusted default-branch `visual_qa` policy, `foreman plan` reports obligations from actual PR paths and linked issue declarations. A changed UI area or shared entry with no readable closing-issue `Visual scenario:` naming one of its recipes keeps an unclassified obligation, with reason `no_closing_issue` or `no_declared_scenario`; its default recipes cannot make Visual QA pass on their own. Adding the closing link or the declared scenarios and pushing again reclassifies the new head. `pair qa-scenario validate` (and `foreman refine <repo> <issue> --apply <file> --validate-visual`) validates declarations and verified reference bytes at the pinned default-branch SHA; the returned `review_id` binds commit, reference digest and acceptance. Editing acceptance on the PR branch marks affected obligations `acceptance_changed` and does not validate them. Plain and offline plans never launch the validator. See the [plan command](../commands.md#foreman-plan) for statuses and options.

### Shared drift in variant cases

When a case covers another width, state or tab of a baseline case, name every element whose shared drift is recorded on that baseline. Listing only the page header leaves other recorded elements open to duplicate findings. Write one `acceptance.accepted_differences` entry per baseline element: the `id` names the element, and the `reason` identifies the baseline case where its drift is recorded. Check the baseline's full list, including content within tabs.

Separately, use `acceptance.details` to state what remains in scope for the variant. For a width variant, keep layout, wrapping and element visibility at that width in scope, including width-specific differences on elements with recorded shared drift. For a state or tab variant, keep the content that appears only in that state or tab in scope. Shared-drift entries accept only the drift recorded on the baseline, not every difference on the named elements.

Width variants may share acceptance details that name no width, and a variant's detail may name its own declared width. Validation refuses a detail naming another width (see [Details the replay can decide](#details-the-replay-can-decide)). Each round judges the part that applies to its own viewport: the detail is covered when that round's evidence decides that part. The latest current-head rounds with identical state and acceptance (details and accepted differences) form one screen. A screen's detail is covered when at least one round covers it; a detail covered by no round leaves the screen and gate inconclusive. A discrepancy still fails the screen, and a blocked round still blocks it. Other assessment limitations cannot be cleared by another width's coverage. The review and gate reasons name the criteria no round covered.

For example, suppose the synthetic baseline case `queue-overview-1200` records shared drift on the queue heading, section tabs and summary cards. A 1600 px width variant could use this acceptance fragment:

```jsonc
// Width variant: acceptance object fragment.
{
  "details": [
    "Review layout, wrapping and element visibility at 1600 px, including the section-tab widths.",
  ],
  "accepted_differences": [
    {
      "id": "queue-heading",
      "reason": "Shared heading drift is recorded on baseline case queue-overview-1200.",
    },
    {
      "id": "section-tabs",
      "reason": "Shared tab styling drift is recorded on baseline case queue-overview-1200.",
    },
    {
      "id": "summary-cards",
      "reason": "Shared card styling drift is recorded on baseline case queue-overview-1200.",
    },
  ],
}
```

An activity-tab state variant with the same shared elements could use this acceptance fragment. Its activity entries remain in scope:

```jsonc
// State variant: acceptance object fragment.
{
  "details": ["Review the activity entries shown only on the activity tab."],
  "accepted_differences": [
    {
      "id": "queue-heading",
      "reason": "Shared heading drift is recorded on baseline case queue-overview-1200.",
    },
    {
      "id": "section-tabs",
      "reason": "Shared tab styling drift is recorded on baseline case queue-overview-1200.",
    },
    {
      "id": "summary-cards",
      "reason": "Shared card styling drift is recorded on baseline case queue-overview-1200.",
    },
  ],
}
```

## Synthetic populated screen

Save the following exact line as `screen.svg` next to the declaration, including its trailing newline. This is a synthetic text rendering of a populated task screen; it contains no real snapshot or answer key.

```svg
<svg xmlns="http://www.w3.org/2000/svg" width="800" height="600"><text x="24" y="48">Tasks: 3 open</text></svg>
```

Save this as `scenario.json` and validate it with `pair qa-scenario validate scenario.json --json`; it exits `0` and prints the review identity.

```json
{
  "version": 1,
  "repository": "example/tasks",
  "implementation": {
    "commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  },
  "reference": {
    "kind": "approved_design",
    "revision": "design-v1",
    "sha256": "62eb7e475eab8a8d6c89dd80a7a2ee31741799f0df01ccb572cd94f0fe411032",
    "path": "screen.svg"
  },
  "state": {
    "scenario": "populated-tasks",
    "id": "three-open"
  },
  "viewport": {
    "width": 800,
    "height": 600,
    "scale": 1
  },
  "fixture": {
    "identity": "synthetic-three-tasks-v1"
  },
  "recipe": {
    "reference": "skills/verify-tasks#populated-screen",
    "revision": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
  },
  "acceptance": {
    "details": ["Show three open tasks and their names."],
    "accepted_differences": []
  }
}
```

## Unavailable reference

This unavailable-reference fixture exits `1` with `reference_unavailable` at `/reference` and no review identity, without trying to fetch the reference.

```json
{
  "version": 1,
  "repository": "example/tasks",
  "implementation": {
    "commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  },
  "reference": {
    "kind": "approved_design",
    "revision": "design-v1",
    "sha256": "62eb7e475eab8a8d6c89dd80a7a2ee31741799f0df01ccb572cd94f0fe411032",
    "unavailable": true,
    "reason": "Approved reference export is not available in this environment."
  },
  "state": {
    "scenario": "populated-tasks",
    "id": "three-open"
  },
  "viewport": {
    "width": 800,
    "height": 600,
    "scale": 1
  },
  "fixture": {
    "identity": "synthetic-three-tasks-v1"
  },
  "recipe": {
    "reference": "skills/verify-tasks#populated-screen",
    "revision": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
  },
  "acceptance": {
    "details": ["Show three open tasks and their names."],
    "accepted_differences": []
  }
}
```

## Pilot architecture and later boundaries

The accepted pilot flow starts with this versioned declaration, then historical replay against a pinned implementation and reviewed reference, and later founder selection of private benchmark cases and thresholds. The validator supplies the input boundary and the replay runner supplies historical execution and evidence. Evaluator answer keys remain private and separate from QA-visible declarations. Reviewed recipe inputs and content digests pin what a later consumer compares; free-form issue shell is never an execution interface.

Model assessment, bounded repair, production gates and issue triage belong to later work. Native drivers and broker/App provisioning are later boundaries too. A native profile records environment identity without promising browser-equivalent actions. No real pilot repository snapshot, private answer key or production defect list belongs in git. This Pair interface does not change the Foreman tracker contract.

## Historical replay

Coordinator recapture proposals reuse this replay path at a pinned default-branch revision, retaining old and new captures and outlining every pixel-difference region on the full comparison while listing selected acceptance details separately. Incidental differences stay visible for disposition; recapture previews never replace approved evidence. A verified `wrong_state` reports the missing state as `unreachable`, preserving the reference for a scoped Decision and post-merge recapture follow-up. Other replay failures remain environment blocks or holds. Updating references still uses the acceptance-only path under existing authority.

In Foreman v2, isolated historical replay executes inside `foreman-diagd` (`/var/run/foreman/diag/diag.sock`) using the packaged Playwright capture shim (`share/foreman/scripts/qa/capture-shim.mjs`) under the credential-free `foreman-diagnostic` account. It makes no GitHub requests or writes and needs no open PR. (The standalone legacy `bin/qa-replay.mjs` CLI was retired in Foreman v2.)

`plan` is the read-only dry run. It validates the reference and reads only local Git objects for the reviewed recipe, then prints its argv, profile, capture requests, budget and planned slot/evidence/scratch paths. It allocates no port, browser, checkout, slot or directory and never resolves a remote revision. `--recipe` must exactly match the repository-relative directory in `recipe.reference`. For direct replay, the resolved `recipe.revision` must be a full lowercase 40-character commit SHA that resolves to itself locally and contains `<recipe-dir>/checks.json`; working-tree edits do not change the recipe.

`run` performs the selected check's declared captures once. It uses a local clone with `--no-hardlinks`, detached at the full `implementation.commit`. It neither fetches nor changes the source checkout; the independent clone has its source remote removed. The runner verifies HEAD and cleanliness before launch, after drive and after capture. Synthetic application data, home, temporary files and browser profile live in per-session scratch. Recipe files are copied from the reviewed revision into a separate frozen directory in scratch; argv arguments beginning with `<recipe-dir>/` point there, while the command's working directory is the historical application checkout. Run argv directly, without shell interpolation.

`run` accepts optional `--setup-argv '<json>'`; `plan` refuses it with exit 2. The value is a JSON array of 1–64 non-empty strings without NUL and an absolute executable as its first entry. After cloning, checking cleanliness, freezing the reviewed recipe and reading named credentials, the runner records the configuration digest and runs this argv directly in the clone before launch. The argv is included in that digest only when supplied. Setup gets the same scrubbed environment and named recipe credentials as launch; its argv is not rewritten to the frozen recipe directory. Foreman supplies an offline pnpm argv with validated store/cache paths under boundary scratch, not an online installer. When the executable is `pnpm` (or `pnpm.mjs`/`pnpm.cjs`), the runner also exports the argv's `--offline`, `--store-dir` and `--config.<name>=<value>` settings as `pnpm_config_*` variables to setup, launch, doctor, drive and cleanup. A later pnpm call in the recipe, such as a frontend build that checks dependencies first, then reuses the same install instead of trying to purge `node_modules` for its default store, which fails without a TTY.

With setup enabled, qa-replay appends `node_modules` to the clone's `.git/info/exclude`. Installed modules no longer count as untracked checkout changes; tracked files remain checked. The install consumes the same session budget, reducing drive time. A nonzero exit, signal or spawn error gives `unavailable_prerequisite` and a first diagnostic of `Dependency install failed: exit <code>`, `Dependency install failed: signal <sig>` or `Dependency install failed: <spawn error>`. Budget expiry gives `timed_out` with `Dependency install failed: budget expired`; cancellation stays `cancelled`. Launch never follows a failed install. Recipe cleanup still runs after install failure and must succeed when no application is running. Install stdout/stderr are process-log artifacts (up to 1 MiB per stream) retained with replay evidence and counted toward the evidence cap; the launch becomes process 2. Scratch cleanup removes installed modules and private caches.

### Reviewed recipe

Pair fixes the browser clock at `2026-01-01T12:00:00.000Z` immediately after creating the persistent context and before navigation. `context.clock.setFixedTime` fixes browser `Date` while timers and animation frames continue to run. A Playwright installation without that API is an unavailable prerequisite. The instant is a Pair constant, not a recipe profile setting. Head and merge-base replays share it; server-rendered times and live product data are not pinned. Product fixtures must make those inputs stable separately.

Use `recipe.revision: "declaration"` when one acceptance-only PR adds or edits a recipe check and its scenario together. Coverage reads the recipe at that PR's head, so the check must exist in the head's `checks.json`. The PR remains eligible for founder bypass or delegated `acceptance-change` approval. Mixing acceptance inputs with UI or other code remains refused.

For trusted default-branch declarations, Foreman resolves `declaration` to the newest commit reachable from the pinned default-branch SHA that changed that declaration file. Under squash merge this is the commit that landed the check and scenario together. History reads are batched across scenarios. Foreman rewrites the pin in memory before validation, coverage, replay and review identity calculation, and passes the resolved declaration to Pair. The resolved SHA is bound by `review_id` and carried in the replay manifest; attestations carry that review identity. Default-branch QA resolves against the merged commit it is assessing, even if the branch has advanced.

Later commits leave the pin stable while the declaration file is unchanged. Any edit to that file, including an accepted-difference edit, re-pins the recipe to the commit containing the edit. Use an explicit SHA when the recipe must remain pinned across declaration edits. Explicit pins retain the requirement that the revision already be on the default branch.

An unresolved self-pin blocks replay with an `unresolved self-pin` reason: GitHub history failures are `held`; an absent declaration commit is `environment_blocked`. Foreman never falls back to the PR head or an unpinned recipe. Pair validation accepts the literal without resolving it; direct Pair replay refuses it with `recipe.revision self-pin was not resolved by Foreman`. Older Pair replay also refuses non-SHA pins; update Pair before validating self-pinned declarations with the tightened schema.

A reviewed recipe `checks.json` follows the version 1 isolated launch/doctor/drive/cleanup recipe envelope: `recipe`, `environment: "isolated"`, `launch: {argv, timeoutSeconds}`, `doctor: {argv}`, `cleanup: {argv}` and `checks`. Each selected check has `id`, `drive: {argv}` and `credentials`, plus:

- `state: {scenario, id}` and `fixture`: must match the declaration's state and synthetic fixture identity.
- `captures`: ordered `screenshot`, `navigate`, `measure`, `hover`, `focus`, `press`, `route`, `release` or `wait` requests, including at least one screenshot. These are the captures declared for the selected scenario/state through its pinned recipe reference.
- `regions`: optional map from lowercase kebab-case names to reviewed CSS selectors.
- `scrolls`: optional map from lowercase kebab-case names to `{selector, to}`. The reviewed selector names a scrollable container; `to` is `"end"` or a non-negative integer pixel offset from its top.
- `clicks`: optional map from lowercase kebab-case names to `{selector}` for reviewed click targets.
- `hovers` and `focuses`: optional maps from lowercase kebab-case names to `{selector}` for reviewed hover and keyboard-focus targets. Malformed scroll, click, hover or focus maps and entries, including unknown entry fields, are unavailable prerequisites.
- `measurements`: optional map from names to `{selector, property}`; properties are `x`, `y`, `width`, `height`, `count`, `text` or `fonts`. Reviewer requests never supply JavaScript.
- `routes`: optional map from lowercase kebab-case names to request rules, described under [Loading and failure states](#loading-and-failure-states).
- `waits`: optional map from lowercase kebab-case names to `{selector, state}` wait conditions, where `state` is `visible` or `hidden`.
- `recording`: `none` (default), `trace`, `video` or `both`. Requested recordings are retained on driver close, including available recordings from non-passing runs.

A `fonts` measurement records the rendered font usage Chromium reports for each matched element through `CSS.getPlatformFontsForNode`, rather than the requested computed `font-family` stack. Its artifact is `{name, property: "fonts", value: [{family, web_font}]}`. `family` is the platform family name; `web_font` is true for a custom web font loaded by the page and false for a system font. Entries are de-duplicated across all selector matches and sorted by family name, with system before web fonts when the same family has both origins. The selector may match at most 64 elements; exceeding that cap fails capture with `Font measurement matches more than 64 elements`. Matches for which Chromium reports no fonts contribute no entries. No matches, or no fonts across all matches, fail with `Measurement target is unavailable`. The worker waits for `document.fonts.ready` and checks the required profile fonts before measuring, then detaches its CDP session even on failure. Existing app-origin request restrictions apply.

The selector must match the text-bearing elements being judged, for example `main p, main h1, main strong`, rather than only a container such as `main` or `body`. The worker does not traverse descendants itself, and Chromium's call inspects only a shallow layout subtree. Deeply nested text may be omitted, or a container may produce `Measurement target is unavailable`, unless its text-bearing elements are also matched. A measurement supports only the text its selector covers; it cannot establish font origin for omitted text.

Declare the measurement and a `{ "op": "measure", "name": "rendered-fonts" }` request in the check's `captures` to retain it in the replay evidence. For example, `"measurements": { "rendered-fonts": { "selector": "main p", "property": "fonts" } }` records the fonts of the matched text elements. The reviewer receives these measurements as evidence and may cite one alongside the full-viewport screenshot for a covered detail; a measurement supports a screenshot and never replaces it.

Acceptance details about font origin, loading or any other property pixels cannot show need a suitable measurement declared in the recipe check and captured as evidence. Without that evidence the detail stays `partial`, even if its pixels look correct. Only font measurements are added here; other non-visual properties still need their own supported evidence.

A screenshot can combine optional `region`, `scroll` and `click` names. For example, these fields belong on the selected reviewed recipe check:

```jsonc
// Selected check fields, alongside id, drive, credentials, state and fixture.
{
  "scrolls": { "panel-end": { "selector": "#panel", "to": "end" } },
  "clicks": { "open-panel": { "selector": "#toggle" } },
  "captures": [
    { "op": "screenshot", "name": "home" },
    {
      "op": "screenshot",
      "name": "panel",
      "click": "open-panel",
      "scroll": "panel-end",
    },
  ],
}
```

The worker clicks first, scrolls second, then captures the page or named region. The container's previous horizontal and vertical offsets are restored after capture, including a failed screenshot. Clicks persist for later session requests. Missing targets and failed clicks or scrolls end capture as non-passing. Declared captures use the same request validator as session requests; invalid names refuse at plan time as `Invalid declared capture`.

Hover, keyboard focus and key presses are separate ordered requests, so several keys can precede one screenshot:

```jsonc
// Selected check fields, alongside id, drive, credentials, state and fixture.
{
  "hovers": { "info": { "selector": "#info" } },
  "focuses": { "replied-trigger": { "selector": "#developer-replied" } },
  "captures": [
    { "op": "hover", "name": "info" },
    { "op": "screenshot", "name": "popover" },
    { "op": "focus", "name": "replied-trigger" },
    { "op": "press", "key": "Tab" },
    { "op": "screenshot", "name": "next-focus" },
  ],
}
```

`hover` holds the pointer over its named target through later screenshots, until another hover or a screenshot's click moves the pointer. `focus` establishes keyboard modality with a Shift press, focuses its named target and verifies that it is the active element matching `:focus-visible`. This also works after pointer interaction. `press` accepts exactly `Tab`, `Shift+Tab`, `Escape`, `Enter`, `Space`, `ArrowUp`, `ArrowDown`, `ArrowLeft` or `ArrowRight`; it has no selector map. Focus and key effects persist for later requests. Missing targets or failed hover, focus or press end capture as non-passing. Each operation retains a JSON artifact with the same `kind` and the exact request in `artifacts[].request`, like `wait`. Unknown keys or operations receive `Unsupported protocol request`; extra fields receive `Unsupported request field`.

These interactions require retained video before assessment can pass. A screenshot after one remains an ordinary full-viewport capture unless it itself carries `region`, `scroll` or `click`. Existing recipes need no new fields, and earlier manifests remain valid. Install the updated Pair replay and assessment schemas before adopting the new operations; older copies refuse them.

#### Loading and failure states

Visual QA otherwise captures a page after its requests settle. A check certifies a loading placeholder or a failed-request panel by declaring named request rules and wait conditions, then applying them as ordered capture steps:

```jsonc
// Selected check fields, alongside id, drive, credentials, state and fixture.
{
  "routes": {
    "history-pending": { "path": "/api/history", "action": "hold" },
    "catalogue-failed": { "path": "/api/catalogue", "action": "abort" },
    "related-error": {
      "path": "/api/related",
      "action": "fulfill",
      "status": 503,
      "body": "responses/related-error.json",
    },
  },
  "waits": {
    "history-placeholder": {
      "selector": "#history output[aria-busy=\"true\"]",
      "state": "visible",
    },
    "history-loaded": {
      "selector": "#history output[aria-busy=\"true\"]",
      "state": "hidden",
    },
  },
  "captures": [
    { "op": "route", "name": "history-pending" },
    { "op": "navigate", "path": "/items/1" },
    { "op": "wait", "name": "history-placeholder" },
    { "op": "screenshot", "name": "viewport" },
    { "op": "release", "name": "history-pending" },
    { "op": "wait", "name": "history-loaded" },
    { "op": "screenshot", "name": "settled" },
  ],
}
```

A rule's `path` is a normalized absolute path under the application origin, without a query or fragment; it matches every application request with exactly that path, whatever its method or query. `hold` keeps each matching request pending without a response. `abort` fails it as a network error. `fulfill` answers with `status` (200–599) and the optional `body`, a file inside the recipe directory named relative to it; its extension sets the content type. Hold and abort rules accept only `path` and `action`. `{ "op": "route", "name": … }` applies a rule from that step on; `{ "op": "release", "name": … }` removes it and lets every request it held continue. Releasing a rule that matched no request ends capture as non-passing with `Route <name> matched no request`, so a check cannot certify a loading state its page never requested. When capture ends for any reason, rules still applied are removed and their held requests are aborted before the browser closes, so a failed wait is reported as such. Rules join the application-origin route handler; service workers stay blocked, so a rule sees every application request.

`{ "op": "wait", "name": … }` waits until the first element matching the condition's selector is visible, or until it is hidden or absent, within 30 seconds or the remaining session budget less a cleanup reserve, whichever is smaller. The reserve is 60 seconds, capped at one quarter of the total session budget, regardless of recording settings. Browser close may use that reserve to finalize recordings. Expiry ends capture as `timed_out` with `Wait condition expired: <name>`. Wait for the placeholder before a loading screenshot: a hold rule fixes the response, but only the wait proves the page has issued the request and rendered its pending state. Screenshots keep animations disabled, so a pulsing placeholder is captured in its first frame and its motion is not reviewed.

For the merge-base capture only, `foreman-diagd` tolerates wait expiry (`degraded_waits`). An expired wait records its unique name in optional manifest `degraded_waits` and adds `Wait condition expired: <name>` to `diagnostics`, without a `wait` artifact; later declared captures continue within the session budget. The manifest may still be `passed` when captures and cleanup succeed. This degraded evidence serves only the pre-existing regional comparison, never head coverage or certification. Head captures remain strict. App startup, navigation, session-budget and cleanup failures keep their existing outcomes.

`plan` validates the maps and steps before any launch, with the same capture validator as `run`. An unknown name, a step field other than `op` and `name`, a path outside the application origin or not normalized, a body file outside the recipe directory or absent from `recipe.revision`, a malformed rule or condition, a release before its rule applies, applying an applied rule again, or applying two rules for the same path at once refuses as an unavailable prerequisite. The `plan` output also lists the check's `routes` and `waits`. A Pair release older than these steps refuses a check that declares one, so install this release before a recipe uses them.

The manifest records each step as an artifact: `route` holds the applied rule with its name and, for a body, `body_sha256`; `release` holds `{name, matched, released}`, the requests the rule matched and the held requests it let continue; `wait` holds the condition. Assessment validates these entries with the rest of the evidence, and pass reuse requires their JSON to be equal.

The root `profile` pins `locale`, `timezone`, `theme` (`light`, `dark` or `no-preference`), `fonts` (a nonempty list), `playwright_version` and `browser_version`. The runner uses Chromium with a fresh persistent profile, the declared viewport and scale, reduced motion, blocked service workers and a headless browser. It refuses version mismatches and checks named fonts through the browser before capture. Install the reviewed font files in the QA account; the profile names and environment versions identify the intended rendering environment, while actual font-file fidelity remains a supervised pilot check. Playwright is operator-provided through an absolute module directory containing `package.json` and `index.mjs`, not a Pair dependency. The trusted capture worker locates installed browser binaries through the QA account's original home/cache or explicit `PLAYWRIGHT_BROWSERS_PATH` (`0` also supports a hermetic Playwright install). Browser processes still receive a private scratch home/cache and the fresh profile. The pinned module's resolved Chromium executable is passed explicitly to the browser launch and recorded as `environment.browser_executable`. A missing module/browser is an unavailable prerequisite. Web replay refuses native profiles.

Launch receives only fixed environment values and explicitly named non-powerful recipe credentials. Powerful GitHub/Git, cloud, package-publication and model credentials recognized by the verification recipe policy are refused. Missing named credentials also refuse. Fixed names include `QA_PORT`, `QA_ORIGIN`, `QA_DATA_DIR`, `QA_RECIPE_DIR`, `QA_SCENARIO`, `QA_STATE` and `QA_FIXTURE`, with private `HOME`, `TMPDIR` and XDG directories. Application and fixture output must go to scratch, not the historical checkout. The doctor command establishes readiness within `launch.timeoutSeconds`. Drive must print exactly one JSON state object, for example `{"scenario":"populated-tasks","id":"three-open"}`, after verifying the actual application state. A different or unreadable state is `wrong_state`; capture does not begin.

### Capture requests

Besides the `route`, `release` and `wait` steps above, a check's `captures` contain requests such as:

```jsonl
{"op":"screenshot","name":"home"}
{"op":"screenshot","name":"home","region":"tasks"}
{"op":"screenshot","name":"panel","click":"open-panel","scroll":"panel-end"}
{"op":"navigate","path":"/tasks"}
{"op":"measure","name":"row-height"}
{"op":"hover","name":"info"}
{"op":"focus","name":"replied-trigger"}
{"op":"press","key":"Escape"}
```

Requests run sequentially under the replay budget. Navigation accepts only paths under the loopback application origin; external origins and redirects are refused. Screenshot/measurement names are lowercase kebab-case. A screenshot must name a reviewed screenshot capture; optional `region`, `scroll` and `click` select reviewed map entries only. Hover and focus requests likewise name entries in the check's `hovers` and `focuses` maps; press accepts only the fixed key allowlist above. Their effects persist to following screenshots. Unknown names are invalid; selectors and scripts are refused. Scroll and click fields are allowed only on screenshots. The manifest's `artifacts[].request` preserves these fields exactly, for example `{"op":"screenshot","name":"panel","click":"open-panel","scroll":"panel-end"}`. Navigation itself produces a JSON artifact. A capture execution failure ends the run as non-passing. SIGINT or SIGTERM cancel; budget expiry times out. Other failures record `termination: "failed"`, and `run_completed` is recorded only after the capture work completes. Manifests from the removed `session` command may also record `finalize` or `stdin_close`. The total budget defaults to 15 minutes and accepts integers from 1 to 60. Cleanup has separate bounded grace periods.

### Evidence and outcomes

Replay manifests include optional `timings`, with nonnegative integer milliseconds: `setup_ms` for the dependency install (zero without `--setup-argv`), `replay_ms` for launch and capture drive excluding expired waits, `expired_wait_ms` for waits that expired (from each request start to expiry), and `cleanup_ms` for cleanup including driver close. All use the replay's injected clock. A satisfied wait counts as replay time; strict head wait failures still write their expired-wait time. Timings vary between otherwise identical runs and are not replay identity. The replay, assessor and closed manifest schema ship together: update the installed `qa_replay.pair` and QA Pair copies before Foreman relies on these fields. Older Pair rejects manifests containing `timings`; older replays omit it.

Evidence lives privately at `<XDG state root>/pair/qa-replay/<session_id>/` (default `~/.local/state`), outside every Git repository. A session directory is mode 0700, artifact files are mode 0600, and an existing session directory is never reused. Scratch and the browser profile are removed; screenshots, measurements, navigation records, request-rule, release and wait records, requested recordings, available command logs and the manifest remain.

The [version 1 manifest schema](../../packages/pair/qa-replay-manifest.schema.json), advertised as `qa-replay` in Pair's interfaces, defines `manifest.json`. It binds the scenario `review_id`, repository, requested commit and verified checkout HEAD, reference kind/revision/digest, resolved recipe revision, recipe/configuration digest, fixed environment names, profile and profile digest, fixture, state, dimensions, runner/Node/OS/Playwright/browser versions and timestamps. Every artifact record repeats session, HEAD and state alongside its request, capture time, relative path and byte digest. Canonical JSON recursively sorts object keys and preserves array order. `manifest.sha256` hashes the exact manifest bytes. Compare these identities and digests when consuming evidence; a file from another run or checkout is not certified by a matching filename. Refused runs may have null identities for prerequisites they could not establish.

A session must capture a screenshot before it can pass, and requested recordings must be retained. Only `passed` with `cleanup.status: "done"` exits 0. Closed non-passing outcomes are `unavailable_prerequisite`, `wrong_state`, `timed_out`, `cancelled`, `failed` and `cleanup_failed`; each exits 1 with a manifest and available diagnostics. Usage or runtime errors, including an unreadable declaration or an unsafe/reused evidence directory, exit 2. `--json` prints the manifest path, its digest, outcome, session and cleanup result; session mode always uses JSON lines. Failed cleanup takes precedence over capture success.

A single `<XDG state root>/pair/qa-replay/slot.json` serializes QA runs across repositories using the same QA account/state root. It records session, repository, runner PID/start identity and budget with mode 0600. A live matching owner refuses immediately and names the holder; dead, recycled and unreadable records are inactive. A short SQLite OS transaction lock (`slot-mutex.sqlite`, mode 0600) makes stale-record replacement and release atomic among simultaneous contenders and releases automatically if the writer dies. Mutex acquisition retries only SQLite BUSY, for at most ten seconds (also limited by the remaining session budget during admission), using the injected clock/sleep; SQLITE_BUSY attempts make no slot-file write. Cleanup release has its own ten-second bound. A busy execution slot still refuses rather than queuing a QA run. It stores no task backlog and is independent of Foreman admission. A completed run releases only its own slot in `finally`.

Application commands and the browser worker start in owned process groups. Recipe commands run beneath a supervised group leader that remains alive until cleanup, including after a short-lived command exits. Its IPC disconnect also terminates its group if the runner dies. Cleanup closes the driver, signals owned groups with SIGTERM then SIGKILL after grace, runs the reviewed cleanup command, stops that command's group too, verifies no live group member remains, removes scratch and releases the slot. Timeout and cancellation follow this same path. Surviving processes, a failed cleanup command or failed resource removal produce `cleanup_failed` and diagnostics.

The recipe cleanup command has its own fixed 60,000 ms allowance, independent of consumed replay time and the recording-read cleanup reserve. Exceeding it follows the bounded cleanup path and reports `cleanup_failed`. Its entry in `manifest.cleanup.diagnostics` identifies recipe cleanup and gives the command's elapsed time and limit: `Operation budget expired: recipe cleanup (elapsed <n> ms, limit <m> ms)`. The elapsed time covers only that command; `timings.cleanup_ms` still covers the entire cleanup phase, including recording reads and process teardown. Nonzero exits and spawn errors retain their `Recipe command failed: ...` diagnostics.

### Synthetic sample and limits

Replay, scenario validation, and QA gate invariants are verified hermetically in the Rust workspace (`crates/foreman-qa`, `crates/foreman-qad`, `crates/foreman-diagd`, `crates/pair-cli`, and `crates/foreman-e2e`) without requiring a live browser, publication account, private snapshot, or remote application:

```sh
cargo test --locked -p foreman-qa -p foreman-qad -p foreman-diagd -p pair-cli -p foreman-e2e
```

The workspace tests cover wrong state, unavailable inputs, process-group cleanup, cancellation, bounded session expiry, and slot contention. Actual Playwright rendering, font fidelity, and the credential-free execution account remain supervised human evaluation work.

## Design mockups

Scenario `acceptance.details` also supply the advisory screen list for changed-part coverage, so details should name the screen or tab they show.

Every committed reference PNG must be a scenario declaration's resolved reference or be listed in that directory's `uncertified.yml`:

```yaml
states:
  - state: Loading
    reference: loading.png
    reason: The reviewed recipe cannot hold the request.
```

The optional record has at most 50 states, each with only non-empty `state` (120 characters), PNG filename `reference` and `reason` (500 characters). References are direct children, cannot contain `/`, `\` or `..`, cannot repeat or also belong to a declaration, and their repository paths are at most 4096 characters. Records are at most 64 KiB. Foreman reads them at the pinned default-branch SHA alongside declarations, and lists the first 50 states by reference path for a pull's closing product issues, with positive `uncertified_omitted` counting further states. Each check writer can drop more trailing entries to fit its 65000-character JSON budget; the visible QA section reports the combined omitted count and points readers to `uncertified.yml`. Invalid records contribute no list. Design classification reports invalid records in directories changed by the design PR and new or modified unrecorded PNGs; older unchanged images are left alone. Record unreachable states with reference images here, and explain rendering limitations in `NOTE.md`. These states qualify coverage and do not fail QA.

Use Pair's `design` skill on a design issue linked to the product issue before implementing new UI without a reference. The skill studies `design.sources`, prototypes, stylesheets, shared components and existing references, then builds a self-contained mockup from simulated data. It does not drive the real application. The founder judges the mockup from the PR's embedded references and merges the approved design; the lane never arms auto-merge.

A repository may configure `design.seed_export: qa/seed.json`, separately from the unvalidated `design.sources` hints. The export is a committed JSON file read at the current trusted default-branch head, never from the design PR head or a historical SHA in the issue:

```jsonc
{
  "version": 1,
  "values": {
    "creator.name": "Ada",
    "creator.tint": "#7a5",
    "creator.count": 2,
    "creator.known": true,
    "creator.order.0": "ada",
  },
  "rules": {
    "avatar": "creator.tint is the precomputed creator-key hash tint",
    "ordering": "creator.order.0 is first",
  },
}
```

`values` is a flat map of exact display strings, numbers or booleans. The product repository precomputes derived display values and ordered keys here. `rules` is a map of strings naming the app's derived view rules (such as avatar tint, ordering and pluralisation) and the keys they govern. Pair and Foreman do not evaluate these rules or application code. Unknown versions, non-object values, non-scalar values and invalid rules refuse. Producing this export belongs to the product repository.

Annotate seeded mockup cells with `data-seed="creator.name"`. The renderer compares whitespace-normalised `textContent` with `String(values[key])`; `data-seed-attr="data-tint"` compares the named attribute's exact value instead. Missing keys and missing attributes mismatch. Unannotated elements are never checked. `NOTE.md` names the annotated keys for each certified state.

For each certified state, pass `--seed-export <export.json> --seed-record <design-dir>/seed-check.yml --seed-state <id>` to `pair qa-mockup render`; the id equals the declaration's `state.id`. Declarations in one design directory sharing an id share one record entry; no uniqueness rule is added. The last two flags require the export and each other. After URL state selection and font readiness, a mismatch refuses with exit 1, reports every `{key, expected, actual}` (unknown keys use `expected: null`, missing attributes use `actual: null`), and leaves no image. With `--json`, mismatches are returned in a `mismatches` array on stdout, with diagnostics on stderr; a clean render adds `seed: {checked, export_sha256}`. Without the export flag rendering stays unchanged.

A clean render with at least one checked cell atomically upserts its state in `seed-check.yml`, written as JSON text (valid YAML): `{ "version": 1, "mockup_sha256": "<sha256>", "export_sha256": "<sha256>", "states": [{"state": "populated", "checked": 5}] }`. It replaces earlier entries when either digest differs. Re-render every certified state after the final mockup or export edit. A zero-cell render writes no record. Every declaration directly in the design directory needs a positive checked count regardless of its optional `issue` owner; valid states listed in `uncertified.yml` are exempt. When the seed cannot produce a state, remove its certified declaration, record the unreachable reference and render it without the seed flags.

For an annotated design PR, Foreman reports missing or invalid records, stale mockup/export digests and missing/zero certified-state counts as acceptance-only defects, using the export at the trusted default-branch commit and design inputs at the PR head. These defects withhold delegation and never fail the gate by themselves. An unreadable mockup (including a large file unavailable through the remote contents reader) reports a defect while certified states remain, because its annotations and digest cannot be checked. A record is evidence of a clean render of those inputs, not proof that the lane ran the tool; Pair review and founder approval remain checks on forged records. With no configured export or no annotations, classification is unchanged. The optional key and record retain contract version 2, and `foreman config --explain` is unchanged.

The acceptance-only PR places `mockup.html`, `NOTE.md`, scenario declarations and reference PNGs under `<scenario_dir>/designs/<product issue>-<slug>/`. Outside that directory it may edit the design's own recipes' `checks.json` and `SKILL.md`, existing scenario declarations explicitly listed in the design issue's touches for re-pinning those recipes, and exact declared generated acceptance companions listed in those touches. There is no application code, change fragment or tooling/configuration edit. Every `.json` in the design directory is a scenario declaration. `NOTE.md` explains reused patterns and sources, certified states and viewport choices, interactions/accessibility and selectors, departures and founder questions with recommendations.

A repository can declare required generated synthetic acceptance data in trusted default-branch policy, for example:

```yaml
visual_qa:
  scenario_dir: qa/scenarios
  ui_paths:
    - paths: [app/**]
      recipes: [skills/browser#sorted]
  generated_acceptance:
    - path: e2e/seed-display.json
      recipes: [skills/browser#sorted]
```

`generated_acceptance` is optional, with at most 20 closed `{path, recipes}` entries and 1–20 recipe references per entry. Paths are normalized repository-relative literal `.json` files: no absolute paths, traversal, backslashes, whitespace, glob syntax or directories. Paths and references within each recipe list cannot repeat. References must belong to the UI/shared policy and resolve in existing recipe evidence. Companions cannot be in the scenario or known recipe directories or match any UI/shared-path mapping. Schema failures use `config-invalid`; invalid associations use the repository error `visual-companion-invalid`. Previously conforming repositories keep their behavior and contract version 2.

Onboard this metadata separately on the default branch before the design correction; PR-head metadata cannot expand the trusted allowlist. Filing or adoption adds the exact policy companions to new lane touches. Existing valid issued touches stay fixed and require an ordinary authorized issue-body amendment before editing an unlisted companion. Touches alone grant no classification authority.

Regenerate the declared, touched companion with the existing repository generator, together with an associated recipe's `checks.json` edit in the same commit. Run the unchanged consistency assertion and record `Evidence result: pass <40-hex head sha> <command>` in PR Checks. Pair review judges generated synthetic-data eligibility and synchronization, including that the generator, assertion and application behavior were not changed to manufacture consistency. Classification runs no generator. It reads each changed declared companion at the exact PR head and requires valid JSON of at most 1 MiB and an associated changed `checks.json`; missing, deleted, unreadable, oversized, malformed or unpaired files create acceptance defects that withhold delegation. A companion-only edit remains an acceptance change and invalidates its associated recipe obligations; it cannot take the non-UI shortcut or carry earlier acceptance results.

This permits the recipe and generated output to pass the existing assertion atomically, with no broken-main interval or extra approval. Undeclared files, neighboring files, application code and mixed implementation still fail the all-files acceptance-only boundary. Review and repository checks still apply. The existing current-head Pair review, issue, grant and design-arming checks remain authoritative; regenerating onto a new head requires fresh Pair review. Pilot repository onboarding, regeneration, merge and deployment are separate work.

The design lane checks every existing check in its own recipe directories against the note's markup contract. If a region, click or wait selector would stop matching, the design PR updates that check to match both the current and designed markup, keeping the current application certifiable until implementation lands. It re-pins the declarations using the changed check by changing only `recipe.revision` to `declaration`, leaving references, digests and acceptance details unchanged. For an already self-pinned declaration, reorder existing keys in its `recipe` object while keeping every parsed value unchanged, so its file history advances to the design merge. The edit must survive required formatting; whitespace alone may be normalized away. Every affected declaration must appear in the PR diff; Pair review checks this as part of re-pinning. It does not inspect other recipe directories. `NOTE.md` names the changed checks and re-pinned declarations and tells the implementing lane to leave `checks.json`, `SKILL.md` and scenario declarations unedited.

`foreman design --file` lists existing declarations under `scenario_dir`, outside `designs/`, whose `recipe.reference` belongs to the policy recipe set. Exact declared generated companion paths for the policy recipe set follow the recipe files, sorted by path, then these declarations, sorted by path; reference images are not listed. Touches are fixed at filing: any affected unlisted declaration requires handing back for refreshed touches. This includes existing declarations for non-policy checks in the same recipe directory and declarations under earlier designs, as well as scenarios added after filing. Foreman's acceptance-only classification gates the changed paths; the filed design issue's Done when makes selector compatibility and re-pinning part of Pair review before founder approval.

Each state is selected by the mockup URL query without interaction. Embed the application's own fonts and all assets in the HTML; certify only states the repository's synthetic fixture can show. Choose viewports with existing repository precedent. Every new design scenario records a top-level positive integer `issue` naming the product issue whose state it certifies, including a later product issue when a design spans stages. Directory membership stays by path. The field is optional in format version 1: an absent or malformed value keeps existing refinement and QA selection behavior, while Pair validation rejects malformed values. Refinement requires only the scenarios in the current issue's design directory whose owner matches or is absent, and refuses a declared scenario naming another issue with `names_other_issue`. PR Visual QA selects an owned scenario only if its owner is among the closing issues, including when matching recipe coverage; a PR with no closing issues selects no owned scenario. Default-branch QA defers a design scenario while its owner is open, using the directory's issue only when the field is absent. Deploy the updated Pair validator before designs start writing `issue`; older validators reject the additional property.

Each scenario uses an `approved_design` reference with `scope: viewport`, the committed PNG's digest, the design branch base SHA as `implementation.commit`, and `recipe.revision: declaration`. The selected check's fixture and state match the scenario, and its captures include a full-viewport screenshot. Validate each declaration with `pair qa-scenario validate`. A font-origin detail cites `rendered-fonts` and needs its own declared measurement in the real recipe, in addition to the screenshot.

Render the local HTML using the native `pair qa-mockup render` command and an operator-provided Playwright module directory containing `package.json` and `index.mjs`:

```sh
pair qa-mockup render <design-dir>/mockup.html --recipe <recipe-dir>#<check-id> --width 800 --height 600 --scale 2 --out <design-dir>/empty.png --playwright /absolute/node_modules/playwright --state-query '?state=empty' --json
```

`render` requires `--recipe`, `--width`, `--height`, `--out` and `--playwright`. Width and height are positive integer CSS pixels; `--scale` is a positive device scale factor (default 1). The output is a full-viewport PNG with scale-derived pixel dimensions, rather than a full-page or region capture. `--state-query` sets the local HTML URL's query; a leading `?` is optional. `--help` prints usage.

The tool reads the selected check and root profile from the local recipe's `checks.json`, applies `locale`, `timezone`, `theme` and required `fonts`, and checks exact `playwright_version` and `browser_version` pins before rendering. It uses a fresh Chromium profile, headless mode, reduced motion and blocked service workers. Every intercepted request outside the `file:` and `data:` schemes refuses the render, as does a page error, missing profile font or version mismatch. It writes to a temporary filename and publishes `--out` only after a clean run; a refusal removes stale or partial output. The tool does not launch the application or execute recipe commands.

Exit status is 0 on success, 1 for those closed refusals, and 2 for usage or runtime failures. Diagnostics go to stderr. `--json` prints the success object below (without the flag it prints the output path, pixel dimensions and fonts):

```jsonc
{
  "width": 800,
  "height": 600,
  "scale": 2,
  "pixel_width": 1600,
  "pixel_height": 1200,
  "out": "/absolute/design-dir/empty.png",
  "fonts_rendered": ["Application Sans"],
}
```

`fonts_rendered` contains sorted, unique family names returned by Chromium's `CSS.getPlatformFontsForNode` for elements throughout the document, rather than the requested CSS font stack. Compare them with the application's stylesheet before approving a reference. The report is not itself an application replay measurement and does not replace the recipe's `rendered-fonts` evidence. Hermetic renderer tests use a synthetic Playwright module, not a real browser or the application's real fonts; a real design lane provides that evidence. Pixel-exact reproducibility across machines is not claimed.
