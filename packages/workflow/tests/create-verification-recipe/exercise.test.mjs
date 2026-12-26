import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  cp,
  mkdtemp,
  readFile,
  readdir,
  stat,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, "../..");
const fixture = join(here, "fixtures");
const source = join(repo, "skills/create-verification-recipe");

const read = (path) => readFile(path, "utf8");

const run = (argv, cwd, env = {}) =>
  spawnSync(argv[0], argv.slice(1), {
    cwd,
    env: { ...process.env, ...env },
    encoding: "utf8",
    timeout: 15000,
  });

const fill = (template, values) =>
  template.replace(/{{(\w+)}}/g, (_, key) => {
    assert.ok(key in values, `missing ${key}`);

    return typeof values[key] === "object"
      ? JSON.stringify(values[key])
      : values[key];
  });

const allFiles = async (root) => {
  const result = [];
  for (const entry of await readdir(root, { withFileTypes: true })) {
    const path = join(root, entry.name);
    if (entry.isDirectory()) result.push(...(await allFiles(path)));
    else result.push(path);
  }

  return result;
};

const treeHash = async (root) => {
  const hash = createHash("sha256");
  for (const file of (await allFiles(root)).sort()) {
    hash.update(file.slice(root.length));
    hash.update(await readFile(file));
  }

  return hash.digest("hex");
};

const hasRunProcess = (token) => {
  const lines = run(["ps", "-A", "-o", "pid=,command="], repo).stdout.split(
    "\n",
  );

  return lines.some(
    (line) => line.includes("notes-app/server.mjs") && line.includes(token),
  );
};

async function createConsumer(root) {
  await cp(join(fixture, "notes-app"), join(root, "notes-app"), {
    recursive: true,
  });
  await cp(join(fixture, "AGENTS.md"), join(root, "AGENTS.md"));
  const recipe = join(root, "skills/verify-notes");
  const answers = JSON.parse(await read(join(fixture, "answers.json")));
  for (const path of await allFiles(join(source, "assets/recipe"))) {
    const target = join(
      recipe,
      path
        .slice(join(source, "assets/recipe").length + 1)
        .replace(/\.tmpl$/, ""),
    );
    await import("node:fs/promises").then(({ mkdir }) =>
      mkdir(dirname(target), { recursive: true }),
    );
    if (path.endsWith("feature.md.tmpl")) continue;
    await writeFile(target, fill(await read(path), answers));
  }
  for (const feature of answers.features) {
    await writeFile(
      join(recipe, "features", feature.file),
      fill(
        await read(join(source, "assets/recipe/features/feature.md.tmpl")),
        feature,
      ),
    );
  }
  await cp(join(fixture, "helpers"), join(recipe, "helpers"), {
    recursive: true,
    preserveTimestamps: true,
  });
  for (const path of await allFiles(recipe)) {
    assert.ok(!(await read(path)).includes("{{"), `unfilled ${path}`);
  }
  const checks = JSON.parse(await read(join(recipe, "checks.json")));
  const skill = await read(join(recipe, "SKILL.md"));
  for (const step of [
    checks.launch,
    checks.doctor,
    checks.cleanup,
    ...checks.checks.map((check) => check.drive),
  ]) {
    assert.ok(skill.includes(`VERIFY_RUN_DIR=<dir> ${step.argv.join(" ")}`));
    for (const command of step.argv)
      assert.ok((await stat(join(recipe, command))).mode & 0o111);
  }
  for (const check of checks.checks) {
    assert.match(check.id, /^[a-z]+(?:-[a-z]+)*$/);
    assert.ok(skill.includes(`skills/verify-notes#${check.id}`));
    await stat(join(recipe, "features", check.feature));
  }
  for (const feature of answers.features) {
    const headings = (await read(join(recipe, "features", feature.file))).match(
      /^## .+$/gm,
    );
    assert.deepEqual(headings, [
      "## Sub-features",
      "## How to get to it (user POV)",
      "## Driving it with HTTP client",
      "## Gotchas",
    ]);
  }
  const checked = run(
    [process.execPath, join(repo, "scripts/check-skills.mjs"), root],
    repo,
  );
  assert.equal(checked.status, 0, checked.stderr || checked.stdout);

  return { recipe, checks };
}

async function checkCleanup(runDir, checks) {
  const missing = [];
  for (const evidence of checks.checks[0].evidence) {
    try {
      await stat(join(runDir, "evidence", evidence));
    } catch {
      missing.push(evidence);
    }
  }

  return { missing, processAlive: hasRunProcess(runDir) };
}

test("package is portable and a generated recipe proves and preserves a real API path", async (t) => {
  for (const path of await allFiles(join(source, "assets/recipe"))) {
    const template = await read(path);
    assert.doesNotMatch(
      template,
      /notes|create-note|HTTP client|skills\/verify-/,
      `${path} assumes the fixture`,
    );
  }
  const root = await mkdtemp(join(tmpdir(), "verification-exercise-"));
  const { recipe, checks } = await createConsumer(root);
  const decoy = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], {
    stdio: "ignore",
  });

  t.after(() => {
    decoy.kill();
  });

  const active = [];

  t.after(() => {
    for (const dir of active)
      run(checks.cleanup.argv, recipe, { VERIFY_RUN_DIR: dir });
  });

  const launch = async () => {
    const dir = await mkdtemp(join(tmpdir(), "verify-notes-run-"));
    active.push(dir);
    let result = run(checks.launch.argv, recipe, { VERIFY_RUN_DIR: dir });
    assert.equal(result.status, 0, result.stderr);
    const before = await treeHash(dir);
    result = run(checks.doctor.argv, recipe, { VERIFY_RUN_DIR: dir });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(await treeHash(dir), before, "doctor changed run directory");
    result = run(checks.checks[0].drive.argv, recipe, { VERIFY_RUN_DIR: dir });
    assert.equal(result.status, 0, result.stderr);

    return dir;
  };

  const normal = await launch();
  let result = run(checks.cleanup.argv, recipe, { VERIFY_RUN_DIR: normal });
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(await checkCleanup(normal, checks), {
    missing: [],
    processAlive: false,
  });
  await assert.rejects(stat(join(normal, "scratch")));
  assert.doesNotThrow(() => process.kill(decoy.pid, 0));

  const lostEvidence = await launch();
  result = run(
    [process.execPath, join(fixture, "broken/cleanup-removes-evidence.mjs")],
    recipe,
    { VERIFY_RUN_DIR: lostEvidence },
  );
  assert.equal(result.status, 0);
  assert.ok((await checkCleanup(lostEvidence, checks)).missing.length > 0);

  const leaked = await launch();
  result = run(
    [process.execPath, join(fixture, "broken/cleanup-noop.mjs")],
    recipe,
    { VERIFY_RUN_DIR: leaked },
  );
  assert.equal(result.status, 0);
  assert.equal((await checkCleanup(leaked, checks)).processAlive, true);
  assert.doesNotThrow(() => process.kill(decoy.pid, 0));
});
