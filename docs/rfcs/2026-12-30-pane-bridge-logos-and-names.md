# Foreman Pane Bridge: Harness/Model Logos & Clean Issue-Centric Naming

**Status**: Verified (findings and proposals) (2026-12-30, `911e003b` — signed off by `gpt-6.3-astra`, high effort)
**Epic**: [#2281](https://github.com/vulcancodehq/foreman/issues/2281)
**Context**: Private single-founder Foreman v2 installation on macOS (local `foremand` + sidecars + Herdr Desktop over `hc`) plus an unattended Linux VPS (`foreman-pane-bridge --source vps-observe`). Low concurrency (typically 1–14 active lanes and 1–4 concurrent review/QA jobs per repo); changes are strictly observability/UI presentation with zero impact on lane admission, security boundaries, or SQLite schema.

## 1. Summary

This plan delivers three improvements to how Foreman mirrors implementer lanes, designers, reviewers, Visual QA jobs, and the coordinator into `hc` / Herdr Desktop (across both local and `vps-observe` sources):

1. **Harness & open-weight model logos:** Replace the hardcoded OSC 7501 `app=foreman` in `foreman-pane-bridge` with a dynamic allowlisted `app` (`claude`, `codex`, `antigravity`, `deepseek`, fallback `foreman`), plus a simple local DeepSeek override in `~/.config/herdr-app/programs.json` + SVG.
2. **Clean, hash-free pane names:** Drop the `fm-` prefix and 6-char UUID suffix across all roles using the 4-char repo prefix (`acme-lane-3837`, `acme-design-3837`, `acme-qa-3837`, `acme-coord`), backed by bounded base-slug sizing (`<= 29` bytes) and deterministic `-2`..`-16` collision suffixing in `HcBackend::place()`.
3. **Issue-linked reviewer names with round:** Name review and discussion panes `<repo4>-review-<issue>-<round>` and `<repo4>-discuss-<issue>-<round>` (e.g. `acme-review-3837-1`), sourcing the issue from `origin_issue` → `corr_issue` → unambiguous tracked-lane `(repo, pr)` match → `pr<N>` fallback.

Per `AGENTS.md` PR discipline (one proposal per PR, shared foundation before consumers), delivery is split into **three small dependent PRs**:

- **Recommended Step 1 (PR 1):** Metadata propagation & VPS projection (`foreman-pane-bridge` + `vps-observe`).
- **PR 2:** Dynamic OSC 7501 `app` logos + Herdr Desktop DeepSeek icon documentation (plus local `~/.config/herdr-app/` setup outside Git).
- **PR 3:** Clean hash-free issue-centric slugs, deterministic `hc` collision suffixing, per-attempt deferred first placement for unseen live start/resume (so designer lanes classify cleanly without touching `foremand` or `contract/`), and naming documentation.

## 2. How It Works Today

- **OSC 7501 status emission (`hc` / Herdr Desktop):**
  - `crates/foreman-pane-bridge/src/osc.rs:10-16,24-42` hardcodes `const APP: &str = "foreman";`, emitted via `crates/foreman-pane-bridge/src/follower.rs:38-52` from `Frame::StateUpdate` (`crates/foreman-pane-bridge/src/wire.rs:20-45`). `Fleet::present()` (`crates/foreman-pane-bridge/src/fleet.rs:693-725`) and `Hub::show_state()` (`crates/foreman-pane-bridge/src/hub.rs:152-159`) compare full `StateUpdate` equality, so updating `app` refreshes a connected terminal live without recreating it.
  - Herdr Desktop (`Herdr.app`) resolves each terminal's sidebar icon (`~/.config/herdr-app/mods/agents/main.js:78-82,185-207`) from its `programs.json` table, where OSC 7501 `app` wins over the foreground process name (`~/.config/herdr-app/AGENTS.md:1075-1095`, `herdr.d.ts:162-178,195-197`).
  - Built-in `Herdr.app` entries include `"claude"` (`icons/claude.svg`, `match: ["claude-code"]`), `"codex"` (`icons/codex.svg`), and `"antigravity"` (`icons/antigravity.svg`, `match: ["agy"]`). Neither `"foreman"` nor `"deepseek"` is built in; custom entries in `~/.config/herdr-app/programs.json` merge live on top of the built-in table (`~/.config/herdr-app/AGENTS.md:87-88,1082-1095`).
  - `crates/foreman-pane-bridge/src/backend/herdr.rs:16-19,79-121,195-244` (`herdr` 0.9.5 CLI backend) uses `view.role.as_str()` for `--agent` lifecycle authority and does not use `view.slug` or OSC 7501 icons.
- **Pane naming (`hc`):**
  - `crates/foreman-pane-bridge/src/model.rs:178-213` builds `fm-<repo4>-<issue>-<uuid6>`, `fm-<repo4>-r<pr>-<uuid6>`, `fm-<repo4>-q<pr>-<uuid6>` / `fm-<repo4>-qa-<uuid6>`, and `fm-<repo4>-coord`, where `short_name(repo)` takes up to 4 lowercase ASCII alphanumeric chars.
  - `crates/foreman-pane-bridge/src/backend/hc.rs:16,254-264,285-302` enforces `hc`'s 32-byte limit (`MAX_NAME_BYTES = 32`) and passes `--name <slug>` once at `hc run` time (`hc` 0.1.23 has no `terminal.rename`). On `name_taken`, `HcBackend::place()` currently tries `{slug}-b` only when `launch.replaces.is_some()` and otherwise falls back to unnamed (`None`).
- **Metadata available upstream:**
  - **Lanes (local):** `foreman status --json` serializes `LaneRecord` (`crates/foremand/src/rpc/founder.rs:925-942,1044`, `crates/foreman-store/src/lanes.rs:89-115`) and `foreman lanes --json` serializes `RepoLaneRow` (`crates/foremand/src/ops/repo_query.rs:20-38,92-108`, `crates/foreman-protocol/src/parity.rs:100-128`). Both already include `route` and `skill: Option<String>` (`"pair:design"` vs `"pair:implement"`). Lane logs emit `MetaEvent::GenerationStart` (`crates/foremand/src/lifecycle/output_log.rs:375-383`) containing `role`, `harness`, and `model` (absent for explicit custom commands). `crates/foreman-pane-bridge/src/source/records.rs:17-98,100-183` currently ignores `skill` on `Row` and `harness` on `Record`.
  - **Live start/resume events:** Neither `WatchEvent::LaneStarted` nor `WatchEvent::LaneResumed` (`crates/foreman-protocol/src/events.rs:21-27,48-54`) carries `skill`. `Observer::run()` (`crates/foreman-pane-bridge/src/observer.rs:689-712`) immediately creates an `Entry` with `designer = false` and calls `ask_lanes(repo)`, so `Bridge::step()` (`crates/foreman-pane-bridge/src/bridge.rs:245-259`) can launch the `hc` pane before `Query::Lanes` returns.
  - **Sidecars (local):** `ReviewJobSummary` (`crates/foreman-protocol/src/observability/review.rs:93-115`) already includes `origin_issue`, `corr_issue`, `harness`, `model`, `round`, `kind`, and `pr`. `AssessmentSummary` (`crates/foreman-protocol/src/observability/qa.rs:115-136`) already includes optional `corr_issue`, `harness`, `model`, and `pr`. `crates/foreman-pane-bridge/src/source/records.rs:219-283` currently ignores `origin_issue`, `corr_issue`, and `harness`.
  - **VPS (`vps-observe`):**
    - `crates/vps-observe/src/verbs/sidecar.rs:18-115` reads `foreman telemetry export`, whose `ReviewJobRecord` and `QaAssessmentRecord` (`crates/foreman-protocol/src/telemetry.rs:228-262,414-473`) already export `origin_issue` (reviews), `corr_issue`, `harness`, and `model` (catalogue-filtered, with unknown IDs mapped to `"custom"`). `vps-observe` currently omits `origin_issue`, `corr_issue`, and `harness`.
    - `crates/vps-observe/src/verbs/foreman.rs:106-130,172-215` projects `ActiveLane` without `skill`.
    - `crates/vps-observe/src/verbs/transcript.rs:121-177` projects `LaneRecord` without `role`, `harness`, or `model` on `Meta` `generation_start` records, and `crates/vps-observe/src/slots.rs:25` enforces a single `Pool::Lane` follow stream (`crates/vps-observe/src/verbs.rs:28-34,80-82`).
    - `crates/vps-observe/src/text.rs:25-41` `name()` rejects `/` and `:`, whereas provider-qualified model IDs can contain them.
- **State persistence:** `crates/foreman-pane-bridge/src/store.rs:24-26,52-58,70-82` persists `Ledger` (`Entry` and `SidecarEntry`) as JSON in `state.json` (version 1).

## 3. Verified Findings

1. **Logos update live via OSC 7501 without recreating terminals.** Emitting a closed allowlist of `app` values (`claude`, `codex`, `antigravity`, `deepseek`, `foreman`) guarantees the OSC 7501 header stays `<= 65` bytes (worst-case total frame 375 bytes `<= MAX_FRAME_BYTES = 512`).
2. **Current-generation evidence only, safe across log-vs-query arrival order.** On routed open-weight runs (e.g. `route = "open-weights"`, `model = "deepseek-v4.1-flash"` under the Claude CLI), `deepseek*` model matching must outrank `harness`. However:
   - A lane resumed onto a different route (`crates/foremand/src/lifecycle/resume.rs:1858-1867`) can switch models/harnesses, and query callbacks (`Input::Lanes`) run independently of log callbacks (`Input::Log`) (`crates/foreman-pane-bridge/src/bridge.rs:292-298,319-336,374-390`).
   - On an event-driven resume of a tracked attempt, `Entry::resume()` must invalidate **`self.route`, `self.model`, and `self.harness` together** (`None`). That way, if the new `generation_start` log arrives _before_ `Input::Lanes`, the first incoming route (`None -> Some(new_route)`) enriches without clearing the fresh `model`/`harness`; whereas a change between two known non-`None` routes (`Some(old) -> Some(new)` with `old != new`) still clears stale `model`/`harness`. On snapshot-driven resume (`Observer::adopt` when `live && !entry.is_live()`), call `entry.resume(None)` **before** `entry.enrich(row)` so the incoming snapshot's route is preserved cleanly.
   - On each `generation_start`, replace `entry.model` and `entry.harness` together from the new generation record.
   - Do **not** add general `gemini` model precedence, because native `agy` runs Gemini models (`crates/foreman-host-config/src/models.rs:165-184`).
   - Resolve a recognized `harness` first, then a recognized `route` (never raw `harness.or(route)`, where an unknown harness value like `"explicit"` would mask a recognized native `route`).
3. **VPS open-weight model logos are best effort when the lane log is unavailable.** `vps-observe` deliberately allows only one concurrent `Pool::Lane` log follow stream (`slots.rs:25`, which any followed lane — native or routed — can occupy) and may have lane transcripts disabled by host policy (`docs/unattended.md:244-261`). Native routes (`claude`, `codex`, `agy`) and sidecars with a recognized harness/model in their summary still resolve immediately, while a routed VPS lane whose lane log is unavailable falls back cleanly to `"foreman"` rather than loosening `vps-observe` stream limits.
4. **Per-attempt deferred first placement avoids the live designer race without touching `foremand` or `contract/`.** Because both `LaneStarted` and first-seen `LaneResumed` lack `skill`, deferring pane creation and log-follow startup for a previously unseen live start/resume until the **matching attempt** is adopted (`Entry::enrich(row)`), that repo's lanes query fails (`Input::Lanes(repo, None)`), or its original 2s observer-clock deadline expires — with at most one follow-up `ask_lanes(repo)` inside the same deadline if an in-flight coalesced `Input::Lanes(repo, Some(rows))` omits the waiting attempt — classifies default `pair:design` lanes before `hc run --name` runs, survives stale `Status` snapshots (`observer.rs:469-479`) and overlapping starts, preserves initial log lines (because `Hub::open()` creates the queue synchronously before effects run, `bridge.rs:245-259`, `hub.rs:131-134`), and leaves `foremand`, `foreman-protocol`, and `contract/schema/watch-event.schema.json` untouched.
5. **PR-to-issue fallback must refuse ambiguity across all view callers.** Multiple issues can share one PR (`entry.rs:206-228`), and Visual QA intentionally withholds `corr_issue` on ambiguity (`crates/foremand/src/ingress/visual_qa/dispatch.rs:420-423,578-609`). The tracked-lane fallback must require `pr.is_some()`, compare `repo` case-insensitively, infer an issue **only** when all matching tracked attempts agree on one distinct issue (else fall back to `pr<N>` or bare `<repo4>-qa`), and be used consistently in both `Observer::views()` (`observer.rs:216`) and `Observer::evict()` (`observer.rs:418-426`).
6. **Slug sizing must reserve exact fixed + suffix widths up front.** Capping every base slug to `<= 29` bytes (`32 - "-16".len()`) by reserving the exact prefix, role, `pr` marker, and `-<round>` lengths before choosing trailing subject digits (worst case: `acme-discuss-pr` 15 + `-` 1 + `u32::MAX` 10 = 26, leaving 3 subject digits → 29 + `-16` = 32 bytes) guarantees every base slug and every `-2`..`-16` suffix fits `<= 32` bytes without ever erasing `-<round>`. Falling back `short_name(repo)` to `"repo"` when empty prevents leading hyphens (e.g. `a/___`).
7. **Retries, panel reviews, and child relocations all benefit from numeric suffixing.** Trying `<slug>`, then `<slug>-2`..`<slug>-16` on `name_taken` only (preserving all other errors for parent fallback at `hc.rs:313-330` and keeping `foreman_id`/`foreman_nonce` ownership intact) handles overlapping retained panes, parallel panel reviews, and live child relocations (`fleet.rs:605-638`; coordinators themselves do not relocate) without random hashes. `coordinator.rs` greetings and `Evicted` history retain the logical base slug.

## 4. Decisions

### Settled founder decisions

1. **Repo prefix & role consistency:** Use the 4-char repo prefix (`short_name(repo)`, fallback `"repo"` when empty), drop `fm-` and the 6-char UUID hash, and align all roles:
   - Implementer lane: `<repo4>-lane-<issue>` (e.g. `acme-lane-3837`)
   - Designer lane: `<repo4>-design-<issue>` (e.g. `acme-design-3837`)
   - Reviewer (review): `<repo4>-review-<issue>-<round>` (e.g. `acme-review-3837-1`), fallback `<repo4>-review-pr<pr>-<round>` (or `<repo4>-review-<round>` if PR is also absent)
   - Reviewer (discuss): `<repo4>-discuss-<issue>-<round>` (e.g. `acme-discuss-3837-1`), fallback `<repo4>-discuss-pr<pr>-<round>`
   - Visual QA: `<repo4>-qa-<issue>` (e.g. `acme-qa-3837`), fallback `<repo4>-qa-pr<pr>` or `<repo4>-qa`
   - Coordinator: `<repo4>-coord` (e.g. `acme-coord`)
2. **DeepSeek icon setup:** Simplest approach — document the `~/.config/herdr-app/programs.json` entry + SVG path and install the local override outside Git (no auto-mutating config code in `foreman-pane-bridge`).
3. **VPS parity:** Include `crates/vps-observe` projection updates (preserving existing grants and single lane-log slot limits; open-weight model logos on VPS are best effort when the lane log is unavailable).

## 5. Proposals (Ordered, One PR Each)

### PR 1 — Metadata propagation & VPS projection (`foreman-pane-bridge` + `vps-observe`)

- **What changes:**
  - `crates/foreman-pane-bridge/src/model.rs`:
    - Add `pub designer: bool` to `LaneRow`.
    - Add `pub harness: Option<String>` and `pub is_generation_start: bool` (or structured `GenerationMeta`) to `LogRecord`.
    - Add `#[serde(default)] pub harness: Option<String>` and `#[serde(default)] pub issue: Option<u64>` to `SidecarRow`.
  - `crates/foreman-pane-bridge/src/source/records.rs`:
    - Parse `skill: Option<String>` on `Row` (`designer = skill.as_deref() == Some("pair:design")`).
    - Parse `harness: Option<String>` on `Record` when `event == Some("generation_start")`.
    - Parse `origin_issue: Option<u64>`, `corr_issue: Option<u64>`, and `harness: Option<String>` on `ReviewRow` (`issue = origin_issue.or(corr_issue)`).
    - Parse `corr_issue: Option<u64>` and `harness: Option<String>` on `AssessmentRow`.
  - `crates/foreman-pane-bridge/src/observer/entry.rs` & `observer.rs`:
    - Add `#[serde(default)] pub harness: Option<String>` to `Entry`.
    - On a **genuine resume** (`ObserverEvent::LaneResumed` — i.e., `resumed.is_some()` in `Observer::run()` — or a snapshot-driven resume when `live && !entry.is_live()` in `Observer::adopt()`), clear `self.route = None`, `self.model = None`, and `self.harness = None` together so the first `route` arriving after resume enriches without erasing a fresh `generation_start` that beat the query reply. Do **not** reset on `ObserverEvent::LaneStarted` (`resumed.is_none()`), because both start and resume currently call `entry.resume(...)` (`observer.rs:642-654,697-711`) and a late `LaneStarted` event must preserve metadata already observed for that generation.
    - In `Observer::adopt()`: on snapshot-driven resume (`live && !entry.is_live()`), reset before calling `entry.enrich(row)` so the incoming snapshot's route is kept.
    - In `Entry::enrich()`: set `self.designer |= row.designer`; if both `self.route` and `row.route` are `Some` and differ, clear stale `self.model` and `self.harness`, then update `self.route`.
    - In `Observer::on_log()`: on `generation_start`, replace `entry.model` and `entry.harness` together from the new generation record (and set `entry.designer |= record.designer`).
    - Add a pure helper `unique_tracked_issue(entries, repo, pr) -> Option<u64>` requiring `pr.is_some()`, case-insensitive repo match, and agreement across all matching tracked attempts on a single distinct issue (zero matches or 2+ distinct issues → `None`).
  - `crates/vps-observe`:
    - `verbs/sidecar.rs`: project `origin_issue`, `corr_issue`, and `harness` (`ExportHarness`) on `Review`; project `corr_issue` and `harness` on `Assessment`.
    - `verbs/foreman.rs`: project `skill` (closed set `"pair:implement"` | `"pair:design"`) on `ActiveLane`.
    - `verbs/transcript.rs`: on `LaneStream::Meta` with `event == Some("generation_start")` only (dropping on stdout/stderr/other events), project validated `role` (closed set `"implementer"` | `"designer"`), `harness` (`ExportHarness`), and `model` (`bounded(..., 64, ...)` allowing `[A-Za-z0-9._:/-]`, credential-scrubbed).
- **Expected effect:** Both local and VPS bridge sources carry accurate, current-generation `harness`, `model`, `designer`, and unambiguous `issue` metadata regardless of log-vs-query arrival order, while staying 100% backwards-compatible with existing `state.json` (version 1) and older `vps-observe` binaries.
- **Prerequisites / safety gates:** Keep `vps-observe` closed-set / credential-scrubbing invariants and existing `Pool::Lane` / transcript-grant gates intact. Load an explicit legacy `state.json` fixture (without new fields on `Entry` and `SidecarRow`) in tests.
- **Done when:** Unit and integration tests in `foreman-pane-bridge` and `vps-observe` pass for: new field parsing, legacy `state.json` deserialization, resume/route-change invalidation tested in **both** arrival orders (`Lanes` before `generation_start`, and `generation_start` before `Lanes`), snapshot-driven resume route retention, unambiguous vs multi-issue PR fallback, and `vps-observe` projection/scrubbing invariants.

### PR 2 — Dynamic OSC 7501 `app` logos + Herdr Desktop DeepSeek docs

- **What changes:**
  - `crates/foreman-pane-bridge/src/model.rs`:
    - Define closed enum `OscApp { Claude, Codex, Antigravity, DeepSeek, Foreman }` (serialized as `"claude"`, `"codex"`, `"antigravity"`, `"deepseek"`, `"foreman"`, `Default = Foreman`).
    - Add pure `resolve_app(model: Option<&str>, harness: Option<&str>, route: Option<&str>) -> OscApp`:
      1. If `model` (lowercased, after stripping any `<provider>/` prefix) starts with `"deepseek"` → `OscApp::DeepSeek`. _(No `gemini` override, preserving `agy`.)_
      2. Match recognized `harness` first (`"claude"` | `"claude-code"` → `Claude`, `"codex"` → `Codex`, `"agy"` | `"antigravity"` → `Antigravity`).
      3. Else match recognized `route` with the same harness mapping.
      4. Else `OscApp::Foreman`.
    - Add `pub app: OscApp` to `AgentView`:
      - `Entry::view()` uses `resolve_app(self.model.as_deref(), self.harness.as_deref(), self.route.as_deref())`.
      - `SidecarEntry::view()` uses `resolve_app(row.model.as_deref(), row.harness.as_deref(), None)`.
      - `health::view()` uses `OscApp::Foreman`.
  - `crates/foreman-pane-bridge/src/wire.rs`, `osc.rs`, `follower.rs`:
    - Add `#[serde(default)] pub app: OscApp` to `StateUpdate`.
    - Update `osc::status(app: OscApp, ...)` to emit `:app={app.as_str()}` (provably bounded header `<= 65` bytes, always within `MAX_FRAME_BYTES = 512`).
    - Pass `update.app` in `follower.rs:Screen::show()`.
    - Leave `HerdrBackend` (`herdr` 0.9.5 CLI) `--agent` unchanged (`view.role.as_str()`).
  - `docs/unattended.md`:
    - Document automatic `hc` / Herdr Desktop harness & DeepSeek logo reporting (noting that on VPS, open-weight model logos are best effort when the lane log is unavailable, and sidecars require a recognized harness/model in their summary) and the `~/.config/herdr-app/programs.json` + `~/.config/herdr-app/foreman-icons/deepseek.svg` override snippet.
  - _(Out-of-repo local rollout after PR 2)_: Install `~/.config/herdr-app/foreman-icons/deepseek.svg` and `~/.config/herdr-app/programs.json` on this Mac and verify rendering in Herdr Desktop.
- **Expected effect:** Implementer lanes, designers, reviewers, and QA jobs display the matching Claude, Codex, Antigravity, or DeepSeek logo in Herdr Desktop's Agents sidebar, updating live on `generation_start` and failover/resume.
- **Prerequisites / safety gates:** Depends on PR 1. Every `OscApp` value is a fixed allowlisted lowercase ASCII token.
- **Done when:** Tests verify OSC 7501 output for all five `OscApp` values, an app-only `StateUpdate` refresh on a live pane, DeepSeek-over-Claude precedence, routed resume onto a custom provider route (e.g. `qwen`) without a log falling back to `foreman` and then switching to `codex` when `generation_start` arrives, primary-account route failover to native `codex` without a log resolving to `codex`, two concurrent routed VPS lanes where only one receives a log stream, and `test/docs.test.ts` passing.

### PR 3 — Clean hash-free issue-centric slugs, `hc` collision suffixing, and per-attempt deferred placement

- **What changes:**
  - `crates/foreman-pane-bridge/src/model.rs`:
    - Update `short_name(repo)` to fall back to `"repo"` when empty.
    - Replace slug builders with exact byte-budget calculation capped at `MAX_BASE_SLUG_BYTES = 29` (`MAX_NAME_BYTES = 32` minus `"-16"`), reserving prefix, role, optional `pr`, and optional `-<round>` lengths before selecting trailing subject digits so `-<round>` is never truncated:
      - `lane_slug(repo, issue, designer)` → `<repo4>-{lane|design}-<issue>`
      - `review_slug(repo, issue, pr, round, is_discussion)` → `<repo4>-{review|discuss}-<issue>-<round>`, fallback `pr<pr>` or bare `<round>`
      - `qa_slug(repo, issue, pr)` → `<repo4>-qa-<issue>`, fallback `pr<pr>` or bare `qa`
      - `coordinator_slug(repo)` → `<repo4>-coord`
  - `crates/foreman-pane-bridge/src/observer.rs` & `observer/entry.rs`:
    - For a previously unseen live `LaneStarted` or `LaneResumed` (created in `Observer::run()`, not yet enriched by `Status`/`Lanes`), record in-memory `awaiting_role_until: Option<i64>` (`now + 2_000`, `#[serde(skip)]`) and `reasked_lanes: bool` (`#[serde(skip)]`).
    - Share one predicate `entry.is_ready_to_show(now)` (`awaiting_role_until.is_none_or(|until| now >= until)`) across both `Observer::views()` and `Observer::follow_entries()` so neither pane creation nor `Follow` starts before classification settles.
    - Clear `awaiting_role_until` **only** when:
      1. the **matching attempt** is adopted (`Entry::enrich(row)`), OR
      2. that repo's lanes query fails (`Input::Lanes(repo, None)`), OR
      3. the entry's original 2s observer-clock deadline expires (`now >= until`).
    - When `Input::Lanes(repo, Some(_))` returns and a waiting entry for that repo is still absent (e.g. a coalesced in-flight query started before a second attempt launched), allow **at most one** follow-up `ask_lanes(repo)` (`!entry.reasked_lanes`) within the entry's original deadline. Existing panes and missed-event handling are untouched.
    - Pass `unique_tracked_issue(&self.ledger.entries, &entry.row.repo, entry.row.pr)` into `SidecarEntry::view()` in **both** `Observer::views()` (`observer.rs:216`) and `Observer::evict()` (`observer.rs:418-426`).
  - `crates/foreman-pane-bridge/src/backend/hc.rs`:
    - Generalize `HcBackend::place()` to try `launch.slug`, then `<slug>-2` through `<slug>-16` (each guaranteed `<= 32` bytes), retrying **only** on `name_taken` (leaving all other errors to parent fallback at `hc.rs:313-330`) before falling back to `None`. Remove the special-case `replaces`-only `-b` branch.
  - `docs/unattended.md`:
    - Document the clean pane naming format, issue-linked reviewer/QA names, and `-2`..`-16` collision suffix behavior.
  - Update existing pane-bridge fixtures and tests (`tests/integration/fixtures/tool.sh` to support selective `name_taken` matching, `backends.rs`, `run.rs`, `sidecars.rs`, `observer/tests/coordinator.rs`, and the immediate-visibility assertions in `observer/tests.rs:274-275,382-391,593-599` while preserving cursor, warning, and approval checks).
- **Expected effect:** All `hc` / Herdr Desktop sidebar panes use noise-free, issue-centric names (`acme-lane-3837`, `acme-design-3837`, `acme-review-3837-1`, `acme-discuss-3837-1`, `acme-qa-3837`, `acme-coord`) with deterministic `-2`..`-16` fallback on retries, panel reviews, and child relocations, and zero changes to `foremand` or `contract/`.
- **Prerequisites / safety gates:** Depends on PR 1 (and stacks cleanly after PR 2). Every generated slug and suffixed candidate satisfies `hc`'s `1..=32` alphanumeric-leading name rule.
- **Done when:** Tests verify all slug variants, empty/unicode repo fallback, `u64::MAX` + `u32::MAX` bounds with `-9`/`-10`/`-16` suffixes preserving the round, exhaustion after 16 named attempts falling back to unnamed, selective `name_taken` retry and relocation, stale-snapshot non-release and coalesced partial-reply follow-up on unseen live start/resume (including failure and 2s timeout on the observer clock), eviction-history slug parity, and `test/docs.test.ts`.

## 6. Not Verified / Post-Launch Measurements

- **Herdr Desktop live rendering of `app=deepseek` with custom `programs.json`:** Supported per `~/.config/herdr-app/AGENTS.md:87-88,1082-1095`, to be verified live during PR 2 local rollout (checking `programs.error` is empty and the 14px child icon renders cleanly in the Agents sidebar).
- **Exact PR insertion counts:** Each of the three stacked PRs is intentionally scoped to one proposal well under `AGENTS.md`'s `<= 600–800` `+insertions` guideline; exact diff sizes will be verified before each push alongside all required Rust and Node checks (`cargo fmt`, `cargo clippy`, `node scripts/check-rust-invariants.ts`, `pnpm test:rust:changed`, `pnpm test:changed`).

## Appendix: Verification Log

Reviewed independently at `911e003b` by `gpt-6.3-astra` (`high` effort) in `hc` across 3 rounds (`ver-a-r1.md`, `ver-a-r2.md`, `ver-a-r3.md`; final verdict: **Signed off**).

| Round / Finding                                                                                     | Disposition              | Material Change                                                                                                                                                                                       |
| --------------------------------------------------------------------------------------------------- | ------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| R1 #1 (P1): Combined PR violates `AGENTS.md:72` one-proposal-per-PR rule                            | Adopted                  | Split into 3 stacked PRs: PR 1 (metadata + `vps-observe`), PR 2 (OSC 7501 logos + DeepSeek docs), PR 3 (clean slugs + `hc` collision suffixing + deferred placement + naming docs).                   |
| R1 #2 (P1): `vps-observe` single `Pool::Lane` slot + stale model on failover                        | Adopted + Held trade-off | Clear stale metadata on genuine resume and route change; kept `vps-observe` single-slot/grant invariants intact and documented VPS open-weight logos as best effort when the lane log is unavailable. |
| R1 #3 (P1): `LaneStarted`-only `skill` misses `LaneResumed` & ripples across `foremand`/`contract/` | Adopted simpler fix      | Dropped `WatchEvent`/`contract/`/`foremand` changes completely; adopted per-attempt deferred placement + deferred log follow inside `foreman-pane-bridge`.                                            |
| R1 #4 (P2): Multi-issue PRs / absent PRs in tracked-lane fallback                                   | Adopted                  | Require `pr.is_some()`, case-insensitive `repo`, and agreement on one distinct `issue` across all matching attempts in both `views()` and `evict()`.                                                  |
| R1 #5 (P2): 16-digit cap overflows 32 bytes; raw `app` filter unbounded                             | Adopted                  | Cap base slugs at `MAX_BASE_SLUG_BYTES = 29` reserving fixed/round widths; closed `OscApp` allowlist in `osc.rs`/`wire.rs`.                                                                           |
| R2 #1 (P1): Late `lanes` reply can erase fresh `generation_start` logo on resume                    | Adopted                  | Clear `route`, `model`, and `harness` together only on genuine resume (not `LaneStarted`), and reset before `enrich` on snapshot-driven resume.                                                       |
| R2 #2 (P1): Stale `Status` or coalesced `Lanes` reply can prematurely release designer gate         | Adopted                  | Release gate only on matching-attempt adoption, repo lanes query failure, or 2s deadline, with at most one follow-up `ask_lanes` inside the original deadline.                                        |
| R2 #3 (P2): Routed custom-route failover test assumption                                            | Adopted                  | Distinguish routed custom-route failover (`foreman` → `codex` on log) from native primary-account failover (`codex` immediately).                                                                     |

Artifacts: retained locally outside the repository (`ver-a-brief.md`, `ver-a-r1.md`, `author-reply-a-r1.md`, `ver-a-r2.md`, `author-reply-a-r2.md`, `ver-a-r3.md`).
