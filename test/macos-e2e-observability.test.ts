import assert from "node:assert/strict";
import {
  chmodSync,
  mkdirSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { isRecord, jsonRecord } from "../scripts/distribution/json.ts";
import {
  LEAK_SENTINEL,
  SPLIT_PEM,
  SYNTHETIC_TOKENS,
} from "../scripts/macos-e2e/drivers/implement-lane.ts";
import { FIXTURE_REPO } from "../scripts/macos-e2e/lib/fixture.ts";
import {
  isScrubbed,
  telemetryRules,
  type Rules,
} from "../scripts/macos-e2e/lib/foreman.ts";
import {
  bundleRules,
  checkRefusals,
  designRules,
  holdsRedactedLeak,
} from "../scripts/macos-e2e/scenarios/observability.ts";
import type { Fields } from "../scripts/packaging/json-fields.ts";
import { sha256 } from "../scripts/packaging/reviewed-notices.ts";
import { CAPABILITY, temporaryDirectory } from "./support/macos-e2e.ts";

const ID = "0b9c1d4e-0000-4000-8000-000000000001";

/** Reads `name=value` pairs. Digits become a number, and nothing becomes null. */
const fields = (pairs: string): Fields =>
  Object.fromEntries(
    pairs.split(" ").map((pair) => {
      const [name = "", value = ""] = pair.split("=");

      return [name, /^\d+$/.test(value) ? Number(value) : value || null];
    }),
  );

const summary = (own: string): Fields => ({
  ...fields(`schema_version=1 ${own}`),
  repo: `repo-${sha256(FIXTURE_REPO).slice(0, 12)}`,
});

const metadata = (own: string): Fields =>
  summary(
    `pr=7 harness=claude model=custom effort= capture_status=complete ended_at_ms= duration_ms= bytes_dropped=0 ${own}`,
  );

const HEAD = `head_sha=${"a".repeat(40)} error_code= transcript_bytes=10`;
const UNLINKED = "corr_issue= corr_attempt_id= corr_source=";

/** One valid record of each kind, newest first, as `foreman telemetry export` writes them. */
const telemetryRecords = () => ({
  qa: {
    ...metadata(
      `kind=qa_assessment started_at_ms=3000 ${HEAD} ${UNLINKED} assessment_id=${ID} target_kind=pr_screens status=completed screens_total=1 screens_passed=1 screens_failed=0 vision_invoked=1`,
    ),
    phases_ms: fields("capture_ms=1 baseline_ms= vision_ms=2 publish_ms=1"),
  },
  review: {
    ...metadata(
      `kind=review_job started_at_ms=2500 ${HEAD} ${UNLINKED} origin_issue=6 origin_attempt_id=${ID} loop_id=${ID} job_id=${ID} reviewer_id=primary job_kind=review scope=full round=1 state=completed verdict=approve admitted_at_ms=2000 discussion_exchanges=0`,
    ),
    phases_ms: fields(
      "context_ms=1 workspace_ms= backend_ms=2 verify_ms= publish_ms=1",
    ),
    findings_by_severity: fields("low=0 medium=0 high=0 blocker=0"),
    resolutions_by_disposition: fields(
      "fix=0 discuss=0 withdrawn=0 maintained=0 resolved=1",
    ),
    verifier_decisions: fields("kept=1 rejected=0 duplicate=0"),
  },
  lane: {
    ...metadata(
      `kind=lane_generation started_at_ms=2000 issue=6 attempt_id=${ID} attempt_num=1 generation=1 role=implementer skill=pair:implement route=primary account=primary provider= current_lane_state=parked_armed outcome= exit_code= park_disposition=manual_parked rounds_reported= followups_count= peak_input_tokens=90 context_window_tokens=200 auto_compact_tokens= compaction_count=0 uncached_input_tokens=10 cached_input_tokens=80 cache_creation_input_tokens= output_tokens=5 bytes_captured=10`,
    ),
    phases_ms: fields("provision_ms=1 spawn_ms= first_observed_pr_ms="),
  },
  refine: {
    ...summary(
      `kind=refine_attempt issue=6 attempt_id=${ID} outcome=refused_gaps failure_code=draft_gaps started_at_ms=1000 ended_at_ms=1030 duration_ms=30 gap_count=1 warning_count=0`,
    ),
    dry_run: true,
    phases_ms: fields("preview_ms=30 apply_ms="),
  },
  closure: {
    ...summary(
      `kind=closure_review review_id=${ID} source_issue=5 source_kind=epic reviewed_leaves=3 product_gaps=1 production_items=0 created_at_ms=900`,
    ),
    has_rfc: true,
  },
  followup: summary(
    "kind=closure_followup source_issue=5 followup_issue=8 wave=1 resolution=created gap_kind=intent_gap leaked_stage=pair_reviewer created_at_ms=800",
  ),
});

const ROW = '{"text":"synthetic"}\n';
const SCREENS = `qa/screens/${ID}.json`;

const BUNDLE_FILES: Readonly<Record<string, string>> = {
  "lane/summary.json": `[\n${ROW}]\n`,
  [`reviews/${ID}.jsonl`]: ROW,
  "qa/a.jsonl": ROW,
  [SCREENS]: ROW,
};

/** Creates a valid bundle of pull request 7 and returns the files that hold its records. */
function writeBundle(directory: string): string[] {
  for (const path of ["", "lane", "reviews", "qa", "qa/screens"])
    mkdirSync(join(directory, path), { mode: 0o700 });
  for (const [path, content] of Object.entries(BUNDLE_FILES))
    write(content)(join(directory, path));
  write(manifest())(join(directory, "manifest.json"));

  return Object.keys(BUNDLE_FILES);
}

const manifest = (change: Fields = {}) =>
  JSON.stringify({
    schema_version: 1,
    sensitivity: "local_founder_only_contains_free_text",
    selector: "pr:7",
    repo: FIXTURE_REPO,
    files: Object.keys(BUNDLE_FILES).map((path) => ({ path })),
    ...change,
  });

type Damage = (path: string) => void;

const write =
  (content: string): Damage =>
  (path) => {
    writeFileSync(path, content, { mode: 0o600 });
  };

const open: Damage = (path) => {
  chmodSync(path, 0o755);
};

const PRIVATE = "the directory is 0700 and each of its files 0600";
const SENSITIVE = "the manifest declares a sensitive schema 1 bundle";
const LISTED = "the manifest names the pull request and every file";
const SCRUBBED = "no capability or token is present";
const VALID = "each expected file holds valid records";

/** Contents of an array file and of a file with one record per line that hold no valid records. */
const CORRUPT = {
  "lane/summary.json": ["", "{", "[]\n", "{}\n", "[{}]\n", "[1]\n", ROW, "[\n"],
  "qa/a.jsonl": ["", "{", "\n", "{}\n", "[]\n", "1\n", "{}", `${ROW}{\n`],
  [SCREENS]: ["{", "[]\n", `[${ROW}]\n`],
};

/** The rule that each damage to a path of a valid bundle breaks. The first one breaks none. */
const BUNDLE_DEFECTS: readonly (readonly [string, string, Damage])[] = [
  ["", "qa/a.jsonl", write(ROW.repeat(2))],
  [PRIVATE, "", open],
  [PRIVATE, "lane", open],
  [PRIVATE, "qa/a.jsonl", open],
  [PRIVATE, "qa/link", symlinkSync.bind(null, "a.jsonl")],
  [SENSITIVE, "manifest.json", write(manifest({ schema_version: 2 }))],
  [SENSITIVE, "manifest.json", write(manifest({ sensitivity: "public" }))],
  [LISTED, "manifest.json", write(manifest({ selector: "pr:8" }))],
  [LISTED, "qa/b.jsonl", write(ROW)],
  ...Object.entries(CORRUPT).flatMap(([path, contents]) =>
    contents.map((content) => [VALID, path, write(content)] as const),
  ),
  [SCRUBBED, "qa/a.jsonl", write(`{"text":"${CAPABILITY}"}\n`)],
];

const broken = (rules: Rules) =>
  Object.keys(rules).filter((rule) => rules[rule] !== true);

const DOCUMENTED = "every record holds exactly its documented metadata";
const ORDERED = "the records are ordered newest first";
const ROUTED = "every routed lane names its model only as custom";
const PSEUDONYM = "each repository appears only as its pseudonym";

const judge = (...records: object[]) => {
  const lines = records.map((record) => `${JSON.stringify(record)}\n`);

  return broken(telemetryRules(lines.join(""), ["known-secret"]));
};

test("a telemetry export breaks the rule that its defect concerns", () => {
  const { qa, review, lane, refine, closure, followup } = telemetryRecords();
  assert.deepEqual(judge(qa, review, lane), []);
  assert.deepEqual(judge(qa, review, lane, refine, closure, followup), []);
  assert.deepEqual(judge(refine, qa, review, lane), [ORDERED]);
  assert.deepEqual(judge(qa, review, lane, followup, closure), [ORDERED]);
  for (const [change, rules] of [
    [{ schema_version: 2 }, ["every record has schema version 1"]],
    [{ started_at_ms: 2_001 }, [ORDERED]],
    [{ started_at_ms: null }, [DOCUMENTED, ORDERED]],
    [{ repo: "repo-0123456789ab" }, [PSEUDONYM]],
    [{ repo: FIXTURE_REPO }, [PSEUDONYM, DOCUMENTED]],
    [{ exit_cause: "x" }, [DOCUMENTED]],
    [{ issue: "abc" }, [DOCUMENTED]],
    [{ attempt_id: null }, [DOCUMENTED]],
    [{ outcome: "arbitrary" }, [DOCUMENTED]],
    [{ park_disposition: "parked_armed" }, [DOCUMENTED]],
    [{ outcome: "It failed badly" }, [DOCUMENTED]],
    [{ outcome: "https://example.test/x" }, [DOCUMENTED]],
    [{ phases_ms: { note: 1 } }, [DOCUMENTED]],
    [{ issue: undefined }, [DOCUMENTED]],
    [{ model: SYNTHETIC_TOKENS[0] }, [DOCUMENTED, SCRUBBED]],
    [{ model: "known-secret" }, [DOCUMENTED, SCRUBBED]],
    [{ model: "internal-project-name" }, [DOCUMENTED]],
    [{ model: "synthetic/scripted" }, [DOCUMENTED]],
    [{ model: "gpt-6.1-sol" }, [DOCUMENTED]],
    [{ model: "sonnet" }, []],
    [{ provider: "e2e-provider" }, []],
    [{ provider: "other-provider" }, [DOCUMENTED]],
    [{ model: "haiku" }, []],
    [{ account: "routed" }, []],
    [{ account: "routed", model: "sonnet" }, [ROUTED]],
    [{ account: "routed", model: null }, [ROUTED]],
    [{ account: "routed", model: "synthetic/scripted" }, [DOCUMENTED, ROUTED]],
    [{ model: CAPABILITY }, [DOCUMENTED, SCRUBBED]],
  ] as const) {
    const found = judge(qa, review, { ...lane, ...change });
    assert.deepEqual(found, rules, JSON.stringify(change));
  }
  assert.deepEqual(judge(lane, qa, review), [ORDERED]);
  const early = { ...review, admitted_at_ms: 3_001 };
  assert.deepEqual(judge(qa, early, lane), [ORDERED]);
  assert.match(judge(qa, review).join(), /^lanes, [\w ]+ all present$/);
  for (const content of ["", "not json\n"])
    assert.notDeepEqual(broken(telemetryRules(content, [])), [], content);
});

test("a secondary reviewer is numbered from 1 to 2^60", () => {
  const { qa, review, lane } = telemetryRecords();

  const isNumbered = (digits: string) => {
    const reviewer_id = `secondary-${digits}`;

    return judge(qa, { ...review, reviewer_id }, lane).length === 0;
  };

  for (const digits of ["1", "1080319412043033076", "1152921504606846976"])
    assert.ok(isNumbered(digits), digits);
  const beyond = ["1152921504606846977", "9".repeat(100)];
  for (const digits of ["", "0", "01", "-1", "1.5", "1n", "1 ", ...beyond])
    assert.ok(!isNumbered(digits), digits);
});

/** The fields that `crates/foreman-protocol/src/telemetry.rs` never leaves empty. */
const ALWAYS_SET: Readonly<Record<string, string>> = {
  qa: "schema_version kind repo assessment_id target_kind status screens_total screens_passed screens_failed vision_invoked started_at_ms capture_status",
  review:
    "schema_version kind repo pr job_id reviewer_id job_kind scope round state discussion_exchanges capture_status findings_by_severity.low findings_by_severity.medium findings_by_severity.high findings_by_severity.blocker resolutions_by_disposition.fix resolutions_by_disposition.discuss resolutions_by_disposition.withdrawn resolutions_by_disposition.maintained resolutions_by_disposition.resolved verifier_decisions.kept verifier_decisions.rejected verifier_decisions.duplicate",
  lane: "schema_version kind repo issue attempt_id attempt_num generation route account harness started_at_ms phases_ms current_lane_state capture_status",
  refine:
    "schema_version kind repo issue attempt_id dry_run outcome started_at_ms ended_at_ms duration_ms phases_ms phases_ms.preview_ms gap_count warning_count",
  closure:
    "schema_version kind repo review_id source_issue source_kind reviewed_leaves has_rfc product_gaps production_items created_at_ms",
  followup:
    "schema_version kind repo source_issue followup_issue wave resolution gap_kind leaked_stage created_at_ms",
};

/** Every field of a record by its path, with a copy of the record that holds another value there. */
const variantsOf = (record: Fields) =>
  Object.entries(record).flatMap(([name, value]) => [
    { field: name, set: (other: unknown) => ({ ...record, [name]: other }) },
    ...Object.keys(isRecord(value) ? value : {}).map((key) => ({
      field: `${name}.${key}`,
      set: (other: unknown) => ({
        ...record,
        [name]: { ...jsonRecord(value), [key]: other },
      }),
    })),
  ]);

test("each telemetry field accepts only values of its own type", () => {
  const records: Readonly<Record<string, Fields>> = telemetryRecords();

  const isDocumented = (record: object) => !judge(record).includes(DOCUMENTED);

  for (const [kind, record] of Object.entries(records)) {
    const required = new Set(ALWAYS_SET[kind]?.split(" "));
    for (const { field, set } of variantsOf(record)) {
      const name = `${kind} ${field}`;
      assert.equal(isDocumented(set(null)), !required.has(field), name);
      assert.ok(!isDocumented(set(undefined)), `${name} is missing`);
      const words = ["", "Some_Word", "a b", "arbitrary"];
      const wrong = [true, -1, 1.5, [], {}, ...words];
      const accepted = wrong.filter((value) => isDocumented(set(value)));
      const isFlag = typeof record[field] === "boolean";
      assert.deepEqual(accepted, isFlag ? [true] : [], name);
    }
  }
});

test("a debug bundle breaks the rule that its defect concerns", (t) => {
  for (const [rule, path, damage] of BUNDLE_DEFECTS) {
    const root = join(temporaryDirectory(t), "bundle");
    const files = writeBundle(root);
    damage(join(root, path));
    const rules = bundleRules(root, { pull: 7, files, secrets: [] });
    assert.equal(broken(rules).join(), rule, path);
  }
});

const withheld = (source: string, reason = "pem_block") =>
  fields(`event=text_withheld reason=${reason} source=${source}`);

/** What a lane's log holds in place of the split key. */
const PEM_RECORDS: readonly Fields[] = [
  { stream: "stderr", text: "[REDACTED_PEM_BLOCK]" },
  withheld("stderr"),
  withheld("stdout"),
  { stream: "stdout", text: '{"tool_use_result":"x… [64512 bytes omitted]"}' },
];

test("a lane's split key counts as redacted only when both streams withheld it", () => {
  const leak = { stream: "stdout", text: `${LEAK_SENTINEL} [REDACTED]` };
  assert.ok(holdsRedactedLeak([...PEM_RECORDS, leak]));
  for (const records of [
    ...PEM_RECORDS.map((_, index) => PEM_RECORDS.toSpliced(index, 1)),
    PEM_RECORDS.with(2, withheld("stdout", "unknown_after_loss")),
  ])
    assert.ok(!holdsRedactedLeak([...records, leak]), JSON.stringify(records));
});

test("no part of the split key may appear in a log or a debug bundle", (t) => {
  const leaks = SPLIT_PEM.stderr
    .slice(1, 4)
    .flatMap((line) => [line.slice(0, 6), line.slice(1, 14)]);
  assert.ok(isScrubbed(`body key k3y ${JSON.stringify(PEM_RECORDS)}`, []));
  for (const leak of leaks) {
    const root = join(temporaryDirectory(t), "bundle");
    const files = writeBundle(root);
    write(`{"text":"${leak}"}\n`)(join(root, "qa/a.jsonl"));
    const rules = bundleRules(root, { pull: 7, files, secrets: [] });
    assert.deepEqual(broken(rules), [SCRUBBED], leak);
  }
});

test("a lane's printed secrets count as redacted only in its own output line", () => {
  const line = `${LEAK_SENTINEL} [REDACTED] [REDACTED] [REDACTED]`;
  for (const record of [
    {},
    { stream: "stderr", text: line },
    { stream: "stdout", text: LEAK_SENTINEL },
    { stream: "stdout", text: "[REDACTED]" },
  ])
    assert.ok(
      !holdsRedactedLeak([...PEM_RECORDS, record]),
      JSON.stringify(record),
    );
  for (const secret of [CAPABILITY, ...SYNTHETIC_TOKENS])
    assert.ok(!isScrubbed(`{"text":"${secret}"}`, []), secret.slice(0, 6));
  assert.ok(isScrubbed(line, ["known"]));
  assert.ok(!isScrubbed(`${line} known`, ["known"]));
  assert.ok(!isScrubbed(line, [""]));
});

test("a designer's log counts only with its own redacted output", () => {
  const text = `${LEAK_SENTINEL} [REDACTED]`;

  const judge = (record: object, change: object = {}) =>
    broken(
      designRules(
        {
          attempt_id: "designer",
          summary: { role: "designer" },
          records: [...PEM_RECORDS, record],
          ...change,
        },
        { attemptId: "designer", secrets: ["known-secret"] },
      ),
    );

  const own = { stream: "stdout", text };
  const [SHOWN, OUTPUT] = [
    "the designer lane's attempt is shown",
    "the lane's own output is shown and redacted",
  ];
  assert.deepEqual(judge(own), []);
  assert.deepEqual(judge({ kind: "meta" }), [OUTPUT]);
  assert.deepEqual(judge(own, { records: undefined }), [OUTPUT]);
  assert.deepEqual(judge(own, { attempt_id: "other" }), [SHOWN]);
  assert.deepEqual(judge(own, { summary: null }), [SHOWN]);
  for (const secret of ["known-secret", CAPABILITY, ...SYNTHETIC_TOKENS])
    assert.deepEqual(judge({ ...own, text: `${text} ${secret}` }), [SCRUBBED]);
});

test("an output path counts as refused only with status 2 and nothing changed", async (t) => {
  const refuse = async (
    exitCode: (path: string) => number,
    create = (existing: string) => {
      writeFileSync(existing, "canary");
    },
  ) => {
    const existing = join(temporaryDirectory(t), "out");
    create(existing);
    await checkRefusals(
      { exitCode: (args) => Promise.resolve(exitCode(args.at(-1) ?? "")) },
      (id, ok) => {
        assert.ok(ok, id);
      },
      { phase: "synthetic", command: ["export"], existing },
    );
  };

  const bundle = (existing: string) => {
    mkdirSync(join(existing, "qa"), { recursive: true });
    writeFileSync(join(existing, "qa/a.jsonl"), "canary");
  };

  const [EXISTING, DANGLING, ALIAS] = [/out$/, /-dangling$/, /-alias$/];
  await refuse(() => 2);
  await refuse(() => 2, bundle);
  for (const [path, status, message] of [
    [EXISTING, 1, /an existing path is refused/],
    [DANGLING, 0, /a link to nothing is refused/],
    [ALIAS, 0, /a link to an existing path is refused/],
  ] as const)
    await assert.rejects(
      refuse((out) => (path.test(out) ? status : 2)),
      message,
    );

  const overwrite = write("overwritten");

  const inside = (name: string, damage: Damage) => (path: string) => {
    damage(join(path, name));
  };

  for (const [path, message, create, damage] of [
    [EXISTING, /refusal of an existing/, undefined, overwrite],
    [DANGLING, /refusal of a link to nothing/, undefined, overwrite],
    [ALIAS, /refusal of a link to an existing/, undefined, overwrite],
    ...[EXISTING, ALIAS].flatMap((out) =>
      [
        inside("qa/a.jsonl", overwrite),
        inside("qa/a.jsonl", rmSync),
        inside("manifest.json", overwrite),
      ].map((damage) => [out, /changes no file/, bundle, damage] as const),
    ),
  ] as const)
    await assert.rejects(
      refuse((out) => {
        if (path.test(out)) damage(out);

        return 2;
      }, create),
      message,
    );
});
