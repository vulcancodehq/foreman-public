import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  mkdtempSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
  rmSync,
  symlinkSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";

const skill = resolve("skills/audit-comments");
const fixture = JSON.parse(
  readFileSync(new URL("./fixtures/repo.json", import.meta.url), "utf8"),
);

function setup(t, extra = {}) {
  const lab = mkdtempSync(join(tmpdir(), "audit-test-"));

  t.after(() => rmSync(lab, { recursive: true, force: true }));

  const repo = join(lab, "repo"),
    out = join(lab, "out");
  mkdirSync(repo);
  mkdirSync(out);

  const git = (...args) => {
    const result = spawnSync("git", args, { cwd: repo, encoding: "utf8" });
    assert.equal(result.status, 0, result.stderr);

    return result.stdout.trim();
  };

  for (const [path, text] of Object.entries({ ...fixture, ...extra })) {
    mkdirSync(dirname(join(repo, path)), { recursive: true });
    writeFileSync(join(repo, path), text);
  }
  git("init");
  git("add", ".");
  git("commit", "-m", "Synthetic mixed-language fixture");

  const run = (script, args) =>
    spawnSync(process.execPath, [join(skill, "scripts", script), ...args], {
      encoding: "utf8",
    });

  const plan = (...args) =>
    run("plan-slices.mjs", [
      "--checkout",
      repo,
      "--rev",
      "HEAD",
      "--out",
      out,
      ...args,
    ]);

  const check = () =>
    run("check-coverage.mjs", [
      "--plan",
      join(out, "plan.json"),
      "--results",
      out,
    ]);

  const save = (slice, sha, changes = {}) =>
    writeFileSync(
      join(out, `slice-${slice.id}.json`),
      JSON.stringify({
        slice: slice.id,
        sha,
        status: "complete",
        files_read: slice.files,
        unread: [],
        findings: [],
        ...changes,
      }),
    );

  return { lab, repo, out, git, run, plan, check, save };
}

test("plans pin committed mixed-language blobs and ignore working-tree edits", (t) => {
  const f = setup(t),
    first = f.plan();
  assert.equal(first.status, 0, first.stderr);
  const plan = JSON.parse(first.stdout);
  assert.equal(plan.sha, f.git("rev-parse", "HEAD"));
  assert.deepEqual(
    plan.slices.flatMap((s) => s.files).sort(),
    Object.keys(fixture).sort(),
  );
  writeFileSync(join(f.repo, "ts/poll.ts"), "working-tree change");
  assert.equal(f.plan().stdout, first.stdout);
  for (const slice of plan.slices) f.save(slice, plan.sha);
  assert.equal(f.check().status, 0);
});

test("binary and oversized committed blobs are named coverage gaps", (t) => {
  const f = setup(t, {
    "bin.dat": "a\0b",
    "large.txt": "x".repeat(256 * 1024 + 1),
  });
  const p = JSON.parse(f.plan().stdout);
  assert.deepEqual(
    p.excluded.map((x) => x.path),
    ["bin.dat", "large.txt"],
  );
  for (const slice of p.slices) f.save(slice, p.sha);
  const result = f.check();
  assert.equal(result.status, 1);
  assert.equal(JSON.parse(result.stdout).gaps.length, 2);
});

test("file and byte limits bound slices and oversized scopes require narrowing", (t) => {
  const f = setup(
    t,
    Object.fromEntries(
      Array.from({ length: 21 }, (_, i) => [`many/${i}.ts`, "x"]),
    ),
  );
  assert.equal(f.plan("--path", "many", "--max-files", "1").status, 1);
  assert.match(
    f.plan("--path", "many", "--max-files", "1").stderr,
    /scope too large/,
  );
  const p = JSON.parse(f.plan("--path", "many", "--max-files", "2").stdout);
  assert.equal(p.slices.length, 11);
  assert.ok(p.slices.every((s) => s.files.length <= 2));
  const bytes = setup(t, {
    "sized/a.txt": "x".repeat(150 * 1024),
    "sized/b.txt": "x".repeat(150 * 1024),
  });
  assert.equal(
    JSON.parse(bytes.plan("--path", "sized").stdout).slices.length,
    2,
  );
});

test("output cannot resolve inside the audited checkout and required arguments fail clearly", (t) => {
  const f = setup(t);
  symlinkSync(f.repo, join(f.lab, "alias"));
  for (const path of [
    f.repo,
    join(f.repo, "new"),
    join(f.lab, "alias", "new"),
  ]) {
    const result = f.plan("--out", path);
    assert.equal(result.status, 2);
    assert.match(result.stderr, /outside/);
  }
  assert.equal(f.run("plan-slices.mjs", []).status, 2);
  assert.equal(f.plan("--max-files", "0").status, 2);
  assert.equal(f.plan("--path", "../escape").status, 2);
});

test("missing, failed, partial, stale and out-of-slice reader results expose named gaps", (t) => {
  const f = setup(t),
    p = JSON.parse(f.plan().stdout),
    slice = p.slices[0];
  for (const s of p.slices.slice(1)) f.save(s, p.sha);

  const verify = (reason) => {
    const result = f.check();
    assert.equal(result.status, 1, result.stderr);
    assert.ok(
      JSON.parse(result.stdout).gaps.some((g) => g.reason.includes(reason)),
      result.stdout,
    );
  };

  verify("missing");
  for (const [change, reason] of [
    [{ status: "failed" }, "failed"],
    [
      {
        status: "partial",
        files_read: [],
        unread: [{ path: slice.files[0], reason: "reader unavailable" }],
      },
      "unread",
    ],
    [{ sha: "f".repeat(40) }, "SHA mismatch"],
    [{ files_read: [] }, "not read"],
    [{ findings: [{ path: "outside.ts" }] }, "outside slice"],
  ]) {
    f.save(slice, p.sha, change);
    verify(reason);
  }
  writeFileSync(join(f.out, `slice-${slice.id}.json`), "null");
  verify("mismatch");
  writeFileSync(join(f.out, `slice-${slice.id}.json`), "{");
  verify("unparsable");
});

test("small directories share bounded slices without exhausting the reader cap", (t) => {
  const f = setup(
    t,
    Object.fromEntries(
      Array.from({ length: 25 }, (_, i) => [
        `tree/dir-${String(i).padStart(2, "0")}/file.ts`,
        "export const value = 1;\n",
      ]),
    ),
  );
  const result = f.plan("--path", "tree");
  assert.equal(result.status, 0, result.stderr);
  const plan = JSON.parse(result.stdout);
  assert.equal(plan.slices.length, 1);
  assert.equal(plan.slices[0].files.length, 25);
});

test("every requested path must match the pinned tree and an empty scope cannot claim coverage", (t) => {
  const f = setup(t);
  mkdirSync(join(f.repo, "uncommitted"));
  writeFileSync(
    join(f.repo, "uncommitted/new.ts"),
    "export const working = true;\n",
  );
  for (const args of [
    ["--path", "missing"],
    ["--path", "ts", "--path", "missing"],
    ["--path", "uncommitted"],
  ]) {
    const result = f.plan(...args);
    assert.equal(result.status, 2, result.stdout);
    assert.match(result.stderr, /match no tracked files/);
  }
  f.git("rm", "-r", ".");
  f.git("commit", "-m", "Synthetic empty tree");
  const result = f.plan();
  assert.equal(result.status, 2, result.stdout);
  assert.match(result.stderr, /no tracked files/);
});
