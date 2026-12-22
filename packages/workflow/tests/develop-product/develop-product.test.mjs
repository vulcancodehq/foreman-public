import test from "node:test";
import assert from "node:assert/strict";
import {
  cpSync,
  mkdtempSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
  rmSync,
  readdirSync,
  statSync,
  symlinkSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { embedStages } from "../../../../scripts/distribution/stages.ts";

const stages = ["shape-product", "plan-release", "publish-backlog"];

const root = resolve(dirname(fileURLToPath(import.meta.url)), "../..");
const checkSkills = join(root, "scripts/check-skills.mjs");

function tempRepo() {
  const dir = mkdtempSync(join(tmpdir(), "develop-product-"));
  cpSync(join(root, "skills"), join(dir, "skills"), { recursive: true });

  return dir;
}

function embeddedRepo() {
  const dir = tempRepo();
  embedStages(join(dir, "skills"));

  return dir;
}

function run(script, args, options = {}) {
  return spawnSync(process.execPath, [script, ...args], {
    encoding: "utf8",
    ...options,
  });
}

function fingerprint(dir) {
  const result = [];

  function walk(base) {
    for (const item of readdirSync(base).sort()) {
      const path = join(base, item);
      if (statSync(path).isDirectory()) walk(path);
      else
        result.push([
          path.slice(dir.length),
          statSync(path).mode & 0o777,
          createHash("sha256").update(readFileSync(path)).digest("hex"),
        ]);
    }
  }

  walk(dir);

  return result;
}

test("embedding copies each stage with SKILL.md renamed STAGE.md and leaves the stage skills unchanged", (t) => {
  const dir = tempRepo();

  t.after(() => rmSync(dir, { recursive: true, force: true }));

  const skills = join(dir, "skills");
  const before = Object.fromEntries(
    stages.map((stage) => [stage, fingerprint(join(skills, stage))]),
  );
  embedStages(skills);
  for (const stage of stages) {
    assert.deepEqual(fingerprint(join(skills, stage)), before[stage], stage);
    assert.deepEqual(
      fingerprint(join(skills, "develop-product/stages", stage)),
      before[stage].map(([path, mode, digest]) => [
        path === "/SKILL.md" ? "/STAGE.md" : path,
        mode,
        digest,
      ]),
      stage,
    );
  }
  assert.deepEqual(
    readdirSync(join(skills, "develop-product/stages")).sort(),
    [...stages].sort(),
  );
  assert.throws(() => embedStages(skills), /Embedded stages already exist/);
});

test("external and escaping develop-product imports fail embedding", (t) => {
  for (const [source, message] of [
    [
      'import "../../../publish-backlog/scripts/publish-backlog.mjs";\n',
      /import leaves develop-product/,
    ],
    ['import yaml from "yaml";\n', /external package import yaml/],
    ['await import("yaml");\n', /external package import yaml/],
    [
      "await import(specifier);\n",
      /dynamic import must use a literal package path/,
    ],
    ['import "./missing.mjs";\n', /missing import target \.\/missing\.mjs/],
  ]) {
    const dir = tempRepo();

    t.after(() => rmSync(dir, { recursive: true, force: true }));

    mkdirSync(join(dir, "skills/develop-product/scripts"));
    writeFileSync(
      join(dir, "skills/develop-product/scripts/injected.mjs"),
      source,
    );
    assert.throws(() => embedStages(join(dir, "skills")), message, source);
  }
});

test("stage symlinks fail embedding", (t) => {
  const dir = tempRepo();

  t.after(() => rmSync(dir, { recursive: true, force: true }));

  symlinkSync("SKILL.md", join(dir, "skills/shape-product/linked.md"));
  assert.throws(
    () => embedStages(join(dir, "skills")),
    /Symlink is not allowed/,
  );
});

test("every skill validates alone without sibling or external imports", (t) => {
  const dir = embeddedRepo();

  t.after(() => rmSync(dir, { recursive: true, force: true }));

  assert.equal(run(checkSkills, [dir]).status, 0);
  const skill = join(dir, "skills/develop-product/SKILL.md");
  writeFileSync(
    skill,
    `${readFileSync(skill, "utf8")}\n[bad](../shape-product/SKILL.md)\n`,
  );
  assert.match(
    run(checkSkills, [dir]).stderr,
    /Skill depends on a file outside its package/,
  );
  const embedded = embeddedRepo();

  t.after(() => rmSync(embedded, { recursive: true, force: true }));

  const packages = readdirSync(join(root, "skills"), { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => entry.name);
  for (const name of packages) {
    const isolated = mkdtempSync(join(tmpdir(), `skill-${name}-`));

    t.after(() => rmSync(isolated, { recursive: true, force: true }));

    mkdirSync(join(isolated, "skills"));
    cpSync(join(embedded, "skills", name), join(isolated, "skills", name), {
      recursive: true,
    });
    assert.equal(run(checkSkills, [isolated]).status, 0, name);

    function visit(folder) {
      for (const entry of readdirSync(folder, { withFileTypes: true })) {
        const file = join(folder, entry.name);
        if (entry.isDirectory()) visit(file);
        else if (file.endsWith(".mjs")) {
          const source = readFileSync(file, "utf8");
          const imports = source.matchAll(
            /\b(?:import|export)\s+[^;]*?\bfrom\s*["']([^"']+)["']|\bimport\s*(?:\(\s*)?["']([^"']+)["']/gu,
          );
          for (const match of imports) {
            const specifier = match[1] ?? match[2];
            if (specifier.startsWith("node:")) continue;
            assert.ok(
              specifier.startsWith("./") || specifier.startsWith("../"),
              `${name}: ${specifier}`,
            );
            const target = resolve(dirname(file), specifier);
            assert.ok(
              target.startsWith(`${join(isolated, "skills", name)}/`),
              `${name}: ${specifier}`,
            );
            assert.ok(statSync(target).isFile(), `${name}: ${specifier}`);
          }
        }
      }
    }

    visit(join(isolated, "skills", name));
  }
});

test("copied publisher helpers preview with only documented offline capabilities", (t) => {
  const isolated = mkdtempSync(join(tmpdir(), "guided-preview-"));

  t.after(() => rmSync(isolated, { recursive: true, force: true }));

  const planning = join(isolated, "planning");
  cpSync(
    join(root, "docs/contracts/examples/mobile"),
    join(planning, "mobile"),
    { recursive: true },
  );
  const snapshot = join(isolated, "mobile-snapshot.json");
  const foreman = join(isolated, "fake-foreman.mjs");
  const gh = join(isolated, "fake-gh.mjs");
  const liveSnapshot = join(isolated, "live-snapshot.json");
  const githubState = join(isolated, "github.json");
  mkdirSync(join(isolated, "empty-bin"));
  symlinkSync(process.execPath, join(isolated, "empty-bin", "node"));
  cpSync(
    join(root, "tests/publish-backlog/fixtures/mobile-snapshot.json"),
    snapshot,
  );
  cpSync(
    join(root, "tests/publish-backlog/fixtures/fake-foreman.mjs"),
    foreman,
  );
  cpSync(join(root, "tests/publish-backlog/fixtures/fake-gh.mjs"), gh);
  cpSync(
    join(root, "tests/publish-backlog/fixtures/live-snapshot.json"),
    liveSnapshot,
  );
  writeFileSync(githubState, JSON.stringify({ issues: [], milestones: [] }));
  symlinkSync(foreman, join(isolated, "empty-bin", "foreman"));
  symlinkSync(gh, join(isolated, "empty-bin", "gh"));
  const embedded = embeddedRepo();

  t.after(() => rmSync(embedded, { recursive: true, force: true }));

  for (const name of ["publish-backlog", "develop-product"]) {
    const packageDir = join(isolated, "skills", name);
    mkdirSync(dirname(packageDir), { recursive: true });
    cpSync(join(embedded, "skills", name), packageDir, { recursive: true });
    const script =
      name === "develop-product"
        ? "stages/publish-backlog/scripts/publish-backlog.mjs"
        : "scripts/publish-backlog.mjs";
    const env = { ...process.env, PATH: join(isolated, "empty-bin") };
    delete env.NODE_PATH;
    const preview = run(
      join(packageDir, script),
      [
        "preview",
        "--manifest",
        join(planning, "mobile/manifest.json"),
        "--planning-home",
        planning,
        "--snapshot",
        snapshot,
        "--foreman",
        foreman,
        "--json",
      ],
      { cwd: isolated, env },
    );
    assert.equal(
      preview.status,
      0,
      `${name}: ${preview.stderr || preview.stdout}`,
    );
    assert.equal(JSON.parse(preview.stdout).status, "ok");
    const live = run(
      join(packageDir, script),
      [
        "preview",
        "--manifest",
        join(planning, "mobile/manifest.json"),
        "--planning-home",
        planning,
        "--repository",
        "synthetic-example/pocket-log",
        "--foreman",
        "foreman",
        "--gh",
        "gh",
        "--json",
      ],
      {
        cwd: isolated,
        env: {
          ...env,
          FAKE_GH_STATE: githubState,
          FAKE_FOREMAN_SNAPSHOT: liveSnapshot,
        },
      },
    );
    assert.equal(live.status, 0, `${name}: ${live.stderr || live.stdout}`);
    assert.equal(JSON.parse(live.stdout).status, "ok");
  }
});
