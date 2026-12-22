import assert from "node:assert/strict";
import * as fs from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { isMap, isSeq, parse, parseDocument } from "yaml";
import { runFormalVerification } from "../scripts/verify-formal.ts";

const temporal = "Error: Temporal properties were violated.";
const root = join(import.meta.dirname, "..");
const auditedBlob = "ce013625030ba8dba906f756967f9e9ca394464a";
const currentBlob = "b16099e4617a8bb3cb9af7c659f5801f441ddd35";
const coveredPath = "covered.rs";

function unexpected(): never {
  throw new Error("Unexpected JAR resolution or Java invocation");
}

test("offline listing discovers consistent manifests and statecharts", async () => {
  const listed: string[] = [];
  const expectedStates = new Map([
    [
      "verify-lane-lifecycle",
      "Starting Running ParkedArmed Resuming Exited Merged Retired",
    ],
    ["verify-store-shutdown", "Open Closing Draining Joining Done"],
  ]);
  const specs = await runFormalVerification(["--list", "--no-download"], {
    log: (line) => listed.push(line),
    resolveJar: unexpected,
    spawnTlc: unexpected,
  });
  assert.equal(specs.length, expectedStates.size);
  assert.deepEqual(
    new Set(specs.map(({ name }) => name)),
    new Set(expectedStates.keys()),
  );
  for (const spec of specs) {
    const covered = Object.keys(spec.covered_files);
    assert.ok(listed.some((line) => line.includes(spec.name)));
    assert.match(spec.sync_commit, /^[\da-f]{40}$/i);
    assert.ok(covered.length && spec.mutations.length);
    for (const path of [
      spec.model,
      spec.config,
      spec.statechart,
      ...covered,
      ...spec.mutations.flatMap(({ config }) => [
        config,
        config.replace(/\.cfg$/, ".tla"),
      ]),
    ])
      assert.ok(fs.statSync(join(root, path)).isFile(), path);

    const markdown = fs.readFileSync(join(root, spec.statechart), "utf8");
    for (const match of markdown.matchAll(/\]\((?:\.\.\/)*(crates\/[^\s)#]+)/g))
      assert.ok(covered.includes(match[1] ?? ""), match[0]);
    const block = /^```mermaid\nstateDiagram-v2\n([\s\S]*?)^```$/m;
    const diagram = block.exec(markdown)?.[1];
    assert.ok(diagram, spec.statechart);
    const edge = /^\s*(\[\*\]|[A-Z]\w*) --> (\[\*\]|[A-Z]\w*)(?:: .+)?$/gm;
    const edges = [...diagram.matchAll(edge)];
    assert.equal(edges.length, diagram.trim().split("\n").length);
    const states = edges
      .flatMap((match) => match.slice(1))
      .filter((state) => state !== "[*]");
    const expected = expectedStates.get(spec.name);
    assert.ok(expected, spec.name);
    assert.deepEqual(
      new Set(states),
      new Set(expected.split(" ")),
      spec.statechart,
    );
  }
});

function writeFixtureManifest(
  root: string,
  coveredFiles: unknown = { [coveredPath]: auditedBlob },
): void {
  const skill = join(root, ".agents/skills/verify-fixture");
  fs.mkdirSync(skill, { recursive: true });
  fs.writeFileSync(
    join(skill, "SKILL.md"),
    `---
name: verify-fixture
sync_commit: "${"a".repeat(40)}"
model: Base.tla
config: Base.cfg
statechart: chart.md
covered_files: ${JSON.stringify(coveredFiles)}
mutations: [{ name: Mutant, config: Mutant.cfg, expected_violation: Target }]
---
`,
  );
}

function fixture(root: string) {
  writeFixtureManifest(root);
  fs.writeFileSync(join(root, coveredPath), "hello\n");
  fs.writeFileSync(join(root, "Base.cfg"), "PROPERTIES Other Target\n");
  fs.writeFileSync(join(root, "Mutant.cfg"), "PROPERTY Target\n");
  const cache = join(homedir(), ".cache/foreman-formal/tla2tools-v1.7.4.jar");

  return (status: number, output: string, baseline = 0) =>
    runFormalVerification(["--model", "verify-fixture", "--no-download"], {
      root,
      log: () => {},
      env: { XDG_CACHE_HOME: "", FOREMAN_TLA_TOOLS_JAR: " \t " },
      resolveJar: async (path, offline) => {
        assert.equal(path, cache);
        assert.ok(offline);

        return path;
      },
      spawnTlc: (_jar, _model, config) =>
        config.endsWith("Base.cfg")
          ? { status: baseline, stdout: "", stderr: "" }
          : { status, stdout: "", stderr: output },
    });
}

test("the baseline must pass and the mutation must fail on the named property", async () => {
  using dir = fs.mkdtempDisposableSync(join(tmpdir(), "foreman-formal-test-"));
  const run = fixture(dir.path);
  for (const diagnostic of [
    "Invariant Target is violated.",
    "Action property Target is violated.",
    "Temporal property Target was violated.",
  ])
    await run(13, `Error: ${diagnostic}`);
  await assert.rejects(run(0, "Error: Invariant Target is violated."));
  await assert.rejects(run(150, "Error: Target could not be parsed."));
  await assert.rejects(run(12, "Error: Invariant TargetOther is violated."));
  await assert.rejects(run(12, "Error: Invariant Target is violated.", 1));
});

test("TLC's generic temporal violation must identify the sole configured property", async () => {
  using dir = fs.mkdtempDisposableSync(join(tmpdir(), "foreman-formal-test-"));
  const run = fixture(dir.path);
  const config = join(dir.path, "Mutant.cfg");
  fs.writeFileSync(config, "PROPERTIES\n Target \\* Other\n");
  await run(13, temporal);
  await assert.rejects(run(1, temporal));
  for (const invalid of [
    "INVARIANT Target",
    "PROPERTY Other",
    "PROPERTIES Target\nOther",
    "PROPERTY Other\nPROPERTY Target",
  ]) {
    fs.writeFileSync(config, invalid);
    await assert.rejects(run(13, temporal), invalid);
  }
  fs.writeFileSync(config, "PROPERTY Target\n");
  fs.writeFileSync(join(dir.path, "Base.cfg"), "PROPERTY Other\n");
  await assert.rejects(run(13, temporal));
});

test("a corrupt cached JAR fails before Java is invoked", async () => {
  using dir = fs.mkdtempDisposableSync(join(tmpdir(), "foreman-formal-test-"));
  const location = join(dir.path, "foreman-formal");
  fs.mkdirSync(location);
  fs.writeFileSync(join(location, "tla2tools-v1.7.4.jar"), "wrong bytes");
  await assert.rejects(
    runFormalVerification(["--no-download"], {
      env: { XDG_CACHE_HOME: dir.path },
      spawnTlc: unexpected,
    }),
    /SHA-256 mismatch/,
  );
});

const offline = { resolveJar: unexpected, spawnTlc: unexpected, log: () => {} };

test("the checkout's formal verification models have no drift", async () => {
  await runFormalVerification(["--check-drift"], offline);
});

test("drift check compares current bytes and reports each changed blob", async () => {
  using dir = fs.mkdtempDisposableSync(join(tmpdir(), "foreman-formal-drift-"));
  const paths = [coveredPath, "another.rs"];
  writeFixtureManifest(
    dir.path,
    Object.fromEntries(paths.map((path) => [path, auditedBlob] as const)),
  );
  for (const path of paths) fs.writeFileSync(join(dir.path, path), "hello\n");
  const deps = { ...offline, root: dir.path };
  await runFormalVerification(["--check-drift"], deps);

  for (const path of paths)
    fs.writeFileSync(join(dir.path, path), "changed ☕\n");
  await assert.rejects(
    runFormalVerification(["--check-drift"], deps),
    (error: Error) => {
      assert.ok(error.message.includes("verify-fixture"));
      const lines = error.message.split("\n");
      for (const path of paths) {
        const line = lines.find((entry) => entry.includes(path));
        assert.ok(line, path);
        assert.ok(line.includes(auditedBlob), line);
        assert.ok(line.includes(currentBlob), line);
      }

      return true;
    },
  );
});

test("drift check rejects invalid coverage and unavailable covered files", async () => {
  using dir = fs.mkdtempDisposableSync(
    join(tmpdir(), "foreman-formal-coverage-"),
  );
  fs.writeFileSync(join(dir.path, coveredPath), "hello\n");
  fs.mkdirSync(join(dir.path, "directory.rs"));
  fs.symlinkSync(coveredPath, join(dir.path, "linked.rs"));
  const deps = { ...offline, root: dir.path };
  for (const invalid of [
    {},
    [coveredPath],
    { [coveredPath]: "invalid" },
    { [coveredPath]: auditedBlob.toUpperCase() },
    { [join(dir.path, coveredPath)]: auditedBlob },
    { [`folder/../${coveredPath}`]: auditedBlob },
  ]) {
    writeFixtureManifest(dir.path, invalid);
    await assert.rejects(
      runFormalVerification(["--check-drift"], deps),
      /SKILL\.md/,
    );
  }
  for (const file of ["missing.rs", "directory.rs", "linked.rs"]) {
    writeFixtureManifest(dir.path, {
      [coveredPath]: auditedBlob,
      [file]: auditedBlob,
    });
    await assert.rejects(
      runFormalVerification(["--check-drift"], deps),
      (error: Error) =>
        error.message.includes("verify-fixture") &&
        error.message.includes(file),
    );
  }
});

test("print-covered emits current blob IDs as a YAML mapping", async () => {
  using dir = fs.mkdtempDisposableSync(join(tmpdir(), "foreman-formal-print-"));
  writeFixtureManifest(dir.path);
  fs.writeFileSync(join(dir.path, coveredPath), "changed ☕\n");
  const printed: string[] = [];
  await runFormalVerification(
    ["--print-covered", "--model", "verify-fixture"],
    {
      ...offline,
      root: dir.path,
      log: (line) => printed.push(line),
    },
  );
  assert.deepEqual(parse(printed.join("\n")), {
    covered_files: { [coveredPath]: currentBlob },
  });
});

test("main CI checks drift before TLC, pins the cache path, and gates on formal verification", () => {
  const ci = parseDocument(
    fs.readFileSync(join(root, ".github/workflows/ci.yml"), "utf8"),
  );
  assert.deepEqual(ci.errors, []);
  const steps = ci.getIn(["jobs", "formal", "steps"]);
  assert.ok(isSeq(steps));
  const actions = steps.items.filter(isMap);
  const uses = actions.map((step) => step.get("uses"));
  assert.ok(
    uses.some(
      (ref) =>
        typeof ref === "string" &&
        /^actions\/setup-java@[0-9a-f]{40}$/.test(ref),
    ),
  );
  const cache = actions.find((step) => {
    const ref = step.get("uses");

    return typeof ref === "string" && /^actions\/cache@[0-9a-f]{40}$/.test(ref);
  });
  assert.ok(cache);
  const cacheHome = "${{ runner.temp }}/foreman-cache";
  assert.equal(cache.getIn(["with", "path"]), `${cacheHome}/foreman-formal`);
  assert.partialDeepStrictEqual(ci.toJS(), {
    jobs: {
      formal: {
        needs: ["changes", "repo-checks"],
        steps: [
          { run: "node scripts/verify-formal.ts --check-drift" },
          {
            run: "node scripts/verify-formal.ts",
            env: { XDG_CACHE_HOME: cacheHome, FOREMAN_TLA_TOOLS_JAR: "" },
          },
        ],
      },
      check: { needs: ["formal"] },
    },
  });
});
