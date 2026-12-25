import assert from "node:assert/strict";
import { test } from "node:test";
import { run } from "../scripts/measure-coordinator.ts";

const baseline = "baseline.jsonl";
const transcript = "session.jsonl";
const args = [transcript, "--baseline", baseline, "--json"];
const nextCommand =
  "FOREMAN_PRETTY_JSON=1 /bin/foreman refine example/synthetic --next --json";

function jsonl(...records: object[]): Buffer {
  return Buffer.from(
    records.map((record) => JSON.stringify(record)).join("\n") + "\n",
  );
}

function assistant(
  tokens: { context: number; output?: number },
  content: object[] = [],
  fields: {
    requestId?: string;
    id?: string;
    uuid?: string;
    isSidechain?: boolean;
  } = {},
) {
  const { id, ...recordFields } = fields;

  return {
    type: "assistant",
    cwd: "/synthetic/private-checkout",
    ...recordFields,
    message: {
      id,
      model: "synthetic-private-model",
      usage: {
        input_tokens: 10,
        cache_creation_input_tokens: 5,
        cache_read_input_tokens: tokens.context - 15,
        output_tokens: tokens.output ?? 0,
      },
      content,
    },
  };
}

function tool(name: string, id: string, input: object) {
  return { type: "tool_use", name, id, input };
}

const bash = (id: string, command: string) => tool("Bash", id, { command });

const next = (id: string) => bash(id, nextCommand);

function result(id: string, content: unknown) {
  return {
    type: "user",
    message: { content: [{ type: "tool_result", tool_use_id: id, content }] },
  };
}

function jsonResult(id: string, content: object) {
  return result(id, JSON.stringify(content));
}

const bytes = (record: object) => Buffer.byteLength(JSON.stringify(record));

function user(content: string) {
  return { type: "user", message: { content } };
}

async function measure(
  session: Buffer,
  command: readonly string[] = args,
  host = jsonl(
    assistant({ context: 900 }, [], { isSidechain: true }),
    assistant({ context: 100 }),
  ),
) {
  const out: string[] = [];
  const err: string[] = [];
  const code = await run([...command], {
    readFile: async (path: string) => {
      if (path === transcript) return session;
      if (path === baseline) return host;
      throw new Error("PRIVATE_FILE_ERROR");
    },
    out: (line) => out.push(line),
    error: (line) => err.push(line),
  });

  return { code, out, err };
}

async function reportOf(session: Buffer, host?: Buffer): Promise<unknown> {
  const { code, out, err } = await measure(session, args, host);
  assert.equal(code, 0, err.join("\n"));
  const report: unknown = JSON.parse(out.join("\n"));

  return report;
}

const listed = '{"complete":false,"candidates":[11],"next":[{"issue":12}]}';
const refineNext = "foreman refine x/y --next --json";
const refineBoth = "foreman refine x/y 11; foreman refine x/y 12 | jq .action";
const closes = `${refineNext} | jq .complete`;
const projected = `${refineNext} | jq -c '[.next[].issue]'`;
const openings: [command: string, output: string, finish?: string][] = [
  [`${refineNext} | jq -r '.next[].issue'`, "11\n12", closes],
  [`${refineNext} |\n  jq -r '.next[].issue'`, "11\n12"],
  [`${refineNext} | jq -r '.next[].issue' >&1`, "11\n12"],
  [`jq . <<< "$config" >/dev/null\n${refineNext}`, listed],
  [`out=$(${refineNext}); jq -r ".next[].issue" <<< "$out"`, "11\n12"],
  [`foreman plan x/y >/dev/null && ${projected}`, "[11,12]"],
  [`${projected}; gh api x --jq '{issue:.number}'`, '[11,12]\n{"issue":99}'],
  ['echo "$(foreman refine "$repo" --next --json | jq -c .)"', listed],
  [nextCommand + " --issue 11 --issue 99", listed],
  [`${refineNext} | jq '.next | length'`, "2"],
  [`${refineNext} | jq '.next[]'`, '{\n "issue": 11\n}\n{\n "issue": 12\n}'],
  ["foreman refine x/y --next | head -5", "#11: redraft — by #99\n#12: adopt"],
  [`foreman plan x/y; ${refineNext} | tee n`, `{"batch":[99]}\n${listed}`],
  [`if :; then (${refineNext}) | jq .; fi`, listed.replaceAll(",", ",\n")],
  [`out=$(${refineNext} | jq -c .); echo "$out"`, listed],
];

function completedPass(opening: (typeof openings)[number]) {
  const [command, output, finish = nextCommand] = opening;
  const finished = finish === closes ? "true" : '{"complete":true}';
  const done = result("finish", finished);
  const after = user("Post-pass reminder PRIVATE_POST_PASS");
  const [doneBytes, afterBytes] = [bytes(done), bytes(after)];
  const session = jsonl(
    assistant({ context: 110, output: 2 }),
    assistant({ context: 120, output: 3 }, [bash("start", command)]),
    result("start", output),
    assistant({ context: 130, output: 5 }, [
      tool("Agent", "verify", {
        description: "Verify #11",
        prompt: "Read drafts/12.md and brief-99.md PRIVATE_PROMPT",
      }),
      bash("refine", output === "2" ? refineBoth : "ls"),
    ]),
    {
      type: "queue-operation",
      operation: "enqueue",
      content:
        "<task-notification><summary>Draft #12 ready PRIVATE_NOTICE</summary></task-notification>",
    },
    assistant({ context: 145, output: 4 }, [bash("finish", finish)]),
    done,
    after,
    assistant({ context: 149 + doneBytes + afterBytes, output: 7 }),
    { type: "attachment", attachment: { content: "PRIVATE_ATTACHMENT" } },
  );

  return { session, doneBytes, afterBytes };
}

const cost = (issue: number, direct_tokens: number, shared_tokens: number) => ({
  issue,
  direct_tokens,
  shared_tokens,
  total_tokens: direct_tokens + shared_tokens,
});

test("reports the host and startup costs and splits shared refinement costs across pass issues", async () => {
  for (const opening of openings) {
    const { session, doneBytes, afterBytes } = completedPass(opening);
    const report = await reportOf(session);
    const shared = doneBytes + 14;
    const upper = Math.ceil(shared / 2);
    assert.partialDeepStrictEqual(
      report,
      {
        baseline_tokens: 100,
        baseline_shape_match: { model: true, cwd: true },
        startup_tokens: 20,
        refinement: {
          pass_opened: true,
          pass_complete: true,
          total_tokens: shared + 15,
          shared_tokens: shared,
          unrelated_tokens: 1,
          issues: [cost(11, 2, upper), cost(12, 12, shared - upper)],
        },
        api_calls: 5,
        post_pass_tokens: afterBytes,
        trailing_output_tokens: 7,
      },
      opening[0],
    );
  }
});

test("deduplicates streaming calls and attributes signed arrivals by byte length", async () => {
  for (const [command, context, output, share, compactions, negatives] of [
    ["gh issue view -R x/y --json body --jq . 12 2>&1", 103, 2, 1, 0, 0],
    ["foreman refine x/y 12 --issue 11 --issue 12 2>&1", 101, 2, -1, 0, 1],
    ["foreman hold x/y 12 --until 99 --reason synthetic", 99, 0, -1, 1, 1],
    ["gh api -X GET repos/x/y/issues/12", 103, 2, 1, 0, 0],
  ] as const) {
    const reply = jsonResult("next", { complete: false, candidates: [11, 12] });
    const first = assistant({ context: 100 }, [], {
      requestId: "request",
      id: "message",
    });
    const duplicate = assistant({ context: 100 }, [next("next")], {
      id: "message",
    });
    const work = assistant({ context: 100 }, [], { uuid: "uuid" });
    const workUpdate = assistant(
      { context: 100, output },
      [bash("issue", command)],
      { uuid: "uuid" },
    );
    const session = jsonl(
      first,
      reply,
      duplicate,
      work,
      user("#12 x"),
      workUpdate,
      user("#11 é"),
      assistant({ context }),
      result("issue", "PRIVATE_ISSUE_RESULT #999 mentions health_changed"),
      assistant({ context: context + 4 }),
    );
    const report = await reportOf(session);
    assert.partialDeepStrictEqual(report, {
      api_calls: 4,
      startup_tokens: 0,
      compaction_events: compactions,
      negative_arrivals: negatives,
      refinement: {
        pass_complete: false,
        total_tokens: output + share + 4,
        shared_tokens: 0,
        issues: [
          { issue: 11, direct_tokens: share },
          { issue: 12, direct_tokens: output + 4 },
        ],
      },
    });
  }
});

test("reports coordinator reference reads by phase and ignores quoted and redirected shell text", async () => {
  const shell = [
    "printf 'foreman refine --next; cat skills/foreman-coordinator/references/quoted.md'",
    "cat <<'EOF' > skills/foreman-coordinator/references/redirect.md",
    "foreman refine --next",
    "cat skills/foreman-coordinator/references/heredoc.md",
    "EOF",
    "sed -e 'skills/foreman-coordinator/references/expression.md' /private/input",
    "cd skills/foreman-coordinator && sed -n '1,10p' \"references/../references/extra.md\"",
  ].join("\n");
  const session = jsonl(
    assistant({ context: 110 }, [
      tool("Read", "prescribed", {
        file_path:
          "/private/skills/foreman-coordinator/references/launch-and-refine.md",
      }),
      bash("extra", shell),
    ]),
    result("extra", "PRIVATE_REFERENCE_TEXT"),
    assistant({ context: 120 }, [bash("start", "2>/dev/null " + nextCommand)]),
    jsonResult("start", { candidates: [11], complete: false }),
    assistant({ context: 130 }, [
      tool("Read", "during", {
        file_path: "/private/skills/foreman-coordinator/references/extra.md",
      }),
    ]),
    result("during", "PRIVATE_REFERENCE_TEXT"),
    assistant({ context: 137 }),
  );
  const report = await reportOf(session);
  assert.ok(
    report && typeof report === "object" && "extra_reference_reads" in report,
  );
  assert.deepEqual(report.extra_reference_reads, [
    {
      path: "references/extra.md",
      phase: "startup",
      reads: 1,
      arrival_tokens: 10,
    },
    {
      path: "references/extra.md",
      phase: "refinement",
      reads: 1,
      arrival_tokens: 7,
    },
  ]);
});

test("reports no open pass when refinement is absent or immediately complete", async () => {
  for (const [command, output, complete] of [
    ["ls", listed, false],
    [nextCommand, '{"complete":true,"candidates":[],"next":[]}', true],
    [`echo '$(${refineNext})'`, listed, false],
    [`echo "\\$(${refineNext})"`, listed, false],
  ] as const) {
    const session = jsonl(
      assistant({ context: 110 }, [bash("next", command)]),
      result("next", output),
      assistant({ context: 120 }),
    );
    assert.partialDeepStrictEqual(await reportOf(session), {
      startup_tokens: complete ? 10 : 20,
      refinement: { pass_opened: false, pass_complete: complete, issues: [] },
      post_pass_tokens: complete ? 10 : 0,
    });
  }
});

test("both report formats omit private transcript data and retain command names", async () => {
  const opening = jsonResult("next", { complete: false, candidates: [11] });
  const supervision = jsonResult("supervise", {
    actions: [{ kind: "verify_merged_pr", detail: "PRIVATE_SUPERVISION" }],
  });
  const [shared, unrelated] = [bytes(opening), bytes(supervision)];
  const session = jsonl(
    assistant({ context: 110 }, [
      bash(
        "read",
        "foreman authority readiness PRIVATE_REPO --profile PRIVATE_PROFILE",
      ),
    ]),
    user("PRIVATE_TEXT"),
    { type: "attachment", attachment: { content: "PRIVATE_ATTACHMENT" } },
    assistant({ context: 150 }, [
      next("next"),
      bash("supervise", "foreman reconcile example/synthetic --json"),
    ]),
    opening,
    supervision,
    assistant({ context: 150 + shared + unrelated }),
  );
  for (const command of [args, args.slice(0, -1)]) {
    const { code, out, err } = await measure(session, command);
    assert.equal(code, 0);
    assert.deepEqual(err, []);
    const rendered = out.join("\n");
    assert.match(rendered, /foreman authority readiness/);
    assert.match(rendered, /foreman refine --next/);
    assert.doesNotMatch(rendered, /PRIVATE_|synthetic|private-checkout/);
  }
  assert.partialDeepStrictEqual(await reportOf(session), {
    refinement: { unrelated_tokens: unrelated, shared_tokens: shared },
  });
});

test("fails at the first unreadable line of either transcript without printing totals", async () => {
  const valid = jsonl(assistant({ context: 100 }));
  for (const invalid of [
    Buffer.from('{"type":"user","text":"PRIVATE_TRUNCATED'),
    Buffer.from([0x7b, 0xc3, 0x28]),
    Buffer.from("\n{}"),
    Buffer.from("[]\n"),
    jsonl({ type: "assistant", message: { usage: { output_tokens: -1 } } }),
    jsonl({ type: "assistant", message: { usage: { input_tokens: "10" } } }),
  ]) {
    const broken = Buffer.concat([
      valid,
      invalid,
      Buffer.from("\nPRIVATE_LATER"),
    ]);
    for (const [file, session, host] of [
      [transcript, broken, valid],
      [baseline, valid, broken],
    ] as const) {
      const { code, out, err } = await measure(session, args, host);
      assert.equal(code, 2);
      assert.deepEqual(out, []);
      assert.match(
        err.join("\n"),
        new RegExp(file.replace(".", "\\.") + ":2\\b"),
      );
      assert.doesNotMatch(err.join("\n"), /PRIVATE_/);
    }
  }
});

test("accepts CRLF and a complete final line and rejects bad arguments or missing calls", async () => {
  const valid = jsonl(assistant({ context: 100 }))
    .toString("utf8")
    .trimEnd();
  assert.equal((await measure(Buffer.from(valid + "\r\n" + valid))).code, 0);
  const host = jsonl(
    { type: "assistant", message: { usage: null } },
    {
      type: "assistant",
      message: {
        usage: {
          input_tokens: 95,
          cache_read_input_tokens: null,
          cache_creation_input_tokens: null,
        },
      },
    },
  );
  assert.partialDeepStrictEqual(await reportOf(Buffer.from(valid), host), {
    baseline_tokens: 95,
    startup_tokens: 5,
  });
  for (const command of [
    [],
    [transcript],
    [...args, "--private-value"],
    [...args, "extra"],
    [...args, "--baseline", baseline],
  ]) {
    const { code, out } = await measure(Buffer.from(valid), command);
    assert.equal(code, 2);
    assert.deepEqual(out, []);
  }
  for (const [session, command] of [
    [jsonl(user("PRIVATE_NO_CALL")), args],
    [Buffer.from(valid), [transcript, "--baseline", "missing.jsonl"]],
  ] as const) {
    const { code, out, err } = await measure(session, command);
    assert.equal(code, 2);
    assert.deepEqual(out, []);
    assert.doesNotMatch(err.join("\n"), /PRIVATE_/);
  }
});
