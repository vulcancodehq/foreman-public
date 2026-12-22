import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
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
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, "../..");
const fixture = join(here, "fixtures");
const source = join(repo, "skills/create-verification-recipe");
const banned = [
  ".cursor",
  "Cursor",
  "Playwright",
  "Cypress",
  "tmux",
  "CDP",
  "disable-model-invocation",
];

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
  for (const path of await allFiles(source)) {
    if (path.endsWith("NOTICE.md")) continue;
    const content = await read(path);
    for (const word of banned)
      assert.ok(!content.includes(word), `${word} in ${path}`);
  }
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

test("maintenance distinguishes map drift, harness gaps and product regressions while retaining evidence", async (t) => {
  const maintenance = await read(
    join(source, "references/recipe-maintenance.md"),
  );
  for (const classification of [
    "Doc drift",
    "Harness gap",
    "Product regression",
  ])
    assert.ok(maintenance.includes(classification), classification);
  for (const state of ["clean", "changed", "blocked"])
    assert.ok(maintenance.includes(`\`${state}\``), state);

  const sourceRoutes = (text) =>
    [
      ...text.matchAll(
        /req\.method === "(GET|POST|DELETE)" && req\.url(?: === "([^"]+)"|\.startsWith\("([^"]+)"\))/g,
      ),
    ]
      .map(
        ([, method, exact, prefix]) => `${method} ${exact ?? `${prefix}<id>`}`,
      )
      .filter((route) => route !== "GET /health");

  const audit = async (root, recipe) => {
    const implemented = new Set(
      sourceRoutes(await read(join(root, "notes-app/server.mjs"))),
    );
    const documented = new Set();
    for (const path of await allFiles(join(recipe, "features"))) {
      for (const [route] of (await read(path)).matchAll(
        /\b(?:GET|POST|DELETE) \/[a-zA-Z0-9/<>-]+/g,
      ))
        documented.add(route);
    }

    return {
      stale: [...documented].filter((route) => !implemented.has(route)).sort(),
      missing: [...implemented]
        .filter((route) => !documented.has(route))
        .sort(),
    };
  };

  const consumer = async (t, variant) => {
    const root = await mkdtemp(join(tmpdir(), "verification-maintenance-"));
    const { recipe, checks } = await createConsumer(root);
    if (variant)
      await cp(join(fixture, variant), join(root, "notes-app/server.mjs"));
    const { launchNotesApp } = await import(
      pathToFileURL(join(recipe, checks.launch.argv[0])).href
    );
    const runs = new Map();

    t.after(() => {
      for (const [dir, child] of runs) {
        run(checks.cleanup.argv, recipe, { VERIFY_RUN_DIR: dir });
        child.kill("SIGKILL");
      }
    });

    const step = (argv, dir) => run(argv, recipe, { VERIFY_RUN_DIR: dir });

    const start = async () => {
      const dir = await mkdtemp(join(tmpdir(), "verify-maintenance-run-"));
      runs.set(dir, await launchNotesApp(dir, recipe));
      const result = step(checks.doctor.argv, dir);
      assert.equal(result.status, 0, result.stderr || result.stdout);

      return dir;
    };

    const cleanup = async (dir, missing = []) => {
      const evidence = join(dir, "evidence");
      const retained = await Promise.all(
        (await allFiles(evidence)).map(async (path) => [
          path,
          await read(path),
        ]),
      );
      const result = step(checks.cleanup.argv, dir);
      assert.equal(result.status, 0, result.stderr);
      const child = runs.get(dir);
      if (child.exitCode === null && child.signalCode === null) {
        const signal = AbortSignal.timeout(3000);
        await once(child, "exit", { signal }).catch((error) => {
          if (!signal.aborted || error.code !== "ABORT_ERR") throw error;
        });
      }
      assert.deepEqual(await checkCleanup(dir, checks), {
        missing,
        processAlive: false,
      });
      await assert.rejects(stat(join(dir, "scratch")));
      for (const [path, content] of retained)
        assert.equal(await read(path), content, `cleanup changed ${path}`);
      assert.match(await read(join(evidence, "cleanup.log")), /^stopped \d+/);
    };

    return { root, recipe, checks, step, start, cleanup };
  };

  const prove = async ({ checks, step, start, cleanup }) => {
    const dir = await start();
    const result = step(checks.checks[0].drive.argv, dir);
    assert.equal(result.status, 0, result.stderr);
    await cleanup(dir);

    return dir;
  };

  await t.test(
    "a passing check does not hide a stale documented route",
    async (t) => {
      const c = await consumer(t);
      await cp(
        join(fixture, "drift/stale-list-notes.md"),
        join(c.recipe, "features/list-notes.md"),
      );
      assert.deepEqual(await audit(c.root, c.recipe), {
        stale: ["GET /notes/recent"],
        missing: [],
      });
      await prove(c);
    },
  );

  await t.test(
    "a passing check does not cover an undocumented delete route",
    async (t) => {
      const c = await consumer(t, "drift/extended-app/server.mjs");
      assert.deepEqual(await audit(c.root, c.recipe), {
        stale: [],
        missing: ["DELETE /notes/<id>"],
      });
      const dir = await c.start();
      const result = c.step(c.checks.checks[0].drive.argv, dir);
      assert.equal(result.status, 0, result.stderr);
      const port = Number(await read(join(dir, "state/port")));
      const note = JSON.parse(
        await read(join(dir, "evidence/create-note/response.json")),
      );
      const response = await fetch(
        `http://127.0.0.1:${port}/notes/${note.id}`,
        {
          method: "DELETE",
        },
      );
      assert.equal(response.status, 204);
      assert.deepEqual(
        await (await fetch(`http://127.0.0.1:${port}/notes`)).json(),
        [],
      );
      await c.cleanup(dir);
    },
  );

  await t.test(
    "a broken helper is isolated by a good drive and its repair passes a fresh lifecycle",
    async (t) => {
      const c = await consumer(t);
      const helper = join(c.recipe, "helpers/drive-create-note.mjs");
      await cp(join(fixture, "broken/drive-wrong-port.mjs"), helper);
      const dir = await c.start();
      const failed = c.step(c.checks.checks[0].drive.argv, dir);
      assert.equal(failed.status, 1, failed.stderr);
      assert.match(failed.stderr, /ENOENT.*missing-port/);
      const independent = c.step(
        [process.execPath, join(fixture, "helpers/drive-create-note.mjs")],
        dir,
      );
      assert.equal(independent.status, 0, independent.stderr);
      await c.cleanup(dir);
      await cp(join(fixture, "helpers/drive-create-note.mjs"), helper);
      const repaired = await prove(c);
      assert.notEqual(repaired, dir);
    },
  );

  await t.test(
    "a proven helper detects lost persistence and failed-drive evidence survives cleanup",
    async (t) => {
      await prove(await consumer(t));
      const c = await consumer(t, "drift/regressed-app/server.mjs");
      assert.deepEqual(await audit(c.root, c.recipe), {
        stale: [],
        missing: [],
      });
      const dir = await c.start();
      const result = c.step(c.checks.checks[0].drive.argv, dir);
      assert.equal(result.status, 1, result.stderr);
      assert.match(result.stderr, /ENOENT.*scratch\/data/);
      const evidence = join(dir, "evidence/create-note");
      const response = JSON.parse(await read(join(evidence, "response.json")));
      assert.equal(response.title, "Proof note");
      assert.deepEqual(
        JSON.parse(await read(join(evidence, "read-back.json"))),
        [],
      );
      assert.deepEqual((await readdir(evidence)).sort(), [
        "read-back.json",
        "request.json",
        "response.json",
      ]);
      await c.cleanup(dir, ["create-note/stored-note.json"]);
    },
  );
});
