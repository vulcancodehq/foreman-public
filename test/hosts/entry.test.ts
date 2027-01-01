import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  mkdirSync,
  readFileSync,
  readdirSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { dirname, join, parse, resolve } from "node:path";
import { test } from "node:test";
import {
  generateDistribution,
  run,
} from "../../scripts/distribution/generate.ts";
import type { SkillHost } from "../support/skill-text.ts";
import {
  AGY_PAIR_SKILLS,
  createRepoFixture,
  disposableHostEnv,
  fixtureToolEnv,
  hasExecutable,
  isExecutable,
  isRecord,
  lanePtyDenied,
  normalizePathEnv,
} from "./support.ts";

const root = resolve(import.meta.dirname, "../..");
const installedRoutes = ["routes", "--cwd", parse(root).root];

type RouteEntry = {
  id: string;
  kind: string;
  available: boolean;
  source: string;
};

function resolveForemanBinary(): string {
  const commonDir = run(root, "git", [
    "rev-parse",
    "--path-format=absolute",
    "--git-common-dir",
  ]);
  const owner = dirname(commonDir);
  for (const candidate of [
    join(root, "target/release/foreman"),
    join(root, "target/debug/foreman"),
    join(owner, "target/release/foreman"),
    join(owner, "target/debug/foreman"),
  ])
    if (isExecutable(candidate)) return candidate;
  const onPath = spawnSync("/bin/sh", ["-c", "command -v foreman"], {
    encoding: "utf8",
  });
  const candidate = onPath.status === 0 ? onPath.stdout.trim() : "";
  if (candidate && isExecutable(candidate)) return candidate;
  throw new Error(
    "Native `foreman` binary not found in target/{release,debug}/foreman or on PATH; run `cargo build --locked -p foreman-cli` first.",
  );
}

function assertNativeSkills(
  cli: string,
  { workDir, home }: { workDir: string; home: string },
  env: NodeJS.ProcessEnv,
): void {
  const source = ["--source", join(root, "skills"), "--json"];
  const install = ["skills", "install", ...source];
  const agy = join(home, ".gemini/config/skills/foreman");
  mkdirSync(agy, { recursive: true });
  const owned = join(agy, "SKILL.md");
  writeFileSync(owned, "operator");
  const refused = spawnSync(cli, install, {
    cwd: workDir,
    env,
    encoding: "utf8",
  });
  assert.equal(refused.status, 1, refused.stderr);
  const report: unknown = JSON.parse(refused.stdout);
  assert.ok(isRecord(report) && Array.isArray(report.skills));
  assert.ok(
    report.skills.some(
      (row: unknown) =>
        isRecord(row) &&
        row.path === agy &&
        row.status === "refused" &&
        row.fix,
    ),
  );
  assert.equal(readFileSync(owned, "utf8"), "operator");
  rmSync(agy, { recursive: true });
  run(workDir, cli, install, env);

  const names = readdirSync(join(root, "skills"), {
    withFileTypes: true,
  }).filter((entry) => entry.isDirectory());
  for (const [host, dir] of [
    ["claude", ".claude/skills"],
    ["codex", ".agents/skills"],
    ["agy", ".gemini/config/skills"],
  ] as const) {
    for (const { name } of names) {
      const file = join(home, dir, name, "SKILL.md");
      assert.equal(
        realpathSync(file),
        join(home, ".state/foreman/rendered-skills", host, name, "SKILL.md"),
      );
      assert.ok(readFileSync(file, "utf8").length > 0);
    }
  }
  const original = readFileSync(owned, "utf8");
  writeFileSync(owned, "stale");
  run(workDir, cli, install, env);
  assert.equal(readFileSync(owned, "utf8"), original);
  run(workDir, cli, ["skills", "status", ...source], env);
}

function parseInstallCommands(raw: string): string[][] {
  const parsed: unknown = JSON.parse(raw);
  assert.ok(isRecord(parsed) && Array.isArray(parsed.install));

  return parsed.install.map((argv: unknown) => {
    assert.ok(
      Array.isArray(argv) && argv.every((item) => typeof item === "string"),
    );

    return argv;
  });
}

function parseRoutes(raw: string): RouteEntry[] {
  const parsed: unknown = JSON.parse(raw);
  assert.ok(isRecord(parsed) && Array.isArray(parsed.routes));

  return parsed.routes.map((entry: unknown) => {
    assert.ok(isRecord(entry));
    assert.equal(typeof entry.id, "string");
    assert.equal(typeof entry.kind, "string");
    assert.equal(typeof entry.available, "boolean");
    assert.equal(typeof entry.source, "string");

    return {
      id: String(entry.id),
      kind: String(entry.kind),
      available: Boolean(entry.available),
      source: String(entry.source),
    };
  });
}

function assertAgyPluginRoutes(
  cli: string,
  paths: { workDir: string; home: string },
  env: NodeJS.ProcessEnv,
): void {
  const route = (id: string, exit = 0) => {
    const result = spawnSync(
      cli,
      [...installedRoutes, "--host", "agy", "--route", id, "--json"],
      { cwd: paths.workDir, env, encoding: "utf8" },
    );
    assert.equal(result.status, exit, result.stderr);
    const entries = parseRoutes(result.stdout);
    assert.equal(entries.length, 1);
    const entry = entries[0];
    assert.ok(entry?.id === id);
    assert.equal(entry.available, exit === 0);

    return entry;
  };

  assert.equal(
    route("coordinate").source,
    join(paths.home, ".gemini/config/skills/foreman-coordinator"),
  );
  const review = route("review");
  assert.equal(review.kind, "plugin");
  for (const skill of AGY_PAIR_SKILLS) {
    const entry = route(`pair:${skill}`);
    if (skill === "review") assert.equal(review.source, entry.source);
    assert.equal(entry.kind, "agy-plugin", `pair:${skill}`);
    assert.equal(
      realpathSync(entry.source),
      realpathSync(
        join(paths.home, ".gemini/config/plugins/pair/skills", skill),
      ),
      `pair:${skill}`,
    );
  }
  run(paths.workDir, "agy", ["plugin", "disable", "pair"], env);
  try {
    assert.equal(route("review", 1).source, "not-found");
    route("pair:config", 1);
  } finally {
    run(paths.workDir, "agy", ["plugin", "enable", "pair"], env);
  }
  assert.deepEqual(route("review"), review);
  assert.equal(route("pair:config").kind, "agy-plugin");
}

test("installed entry routes, target guards, no tracker access and host discovery", (t) => {
  const cli = resolveForemanBinary();
  const normalizedPath = normalizePathEnv();
  const agyAvailable = hasExecutable("agy", normalizedPath);
  if (!agyAvailable)
    t.diagnostic("agy not found on PATH; skipping real agy entry checks");
  const { lab, source } = createRepoFixture(root, {
    prefix: "foreman-entry-hosts-",
  });
  try {
    const release = generateDistribution({
      source,
      destination: join(lab, "release"),
    });
    const home = join(lab, "home");
    const workDir = join(lab, "work");
    mkdirSync(join(home, ".codex"), { recursive: true });
    mkdirSync(workDir, { recursive: true });
    const env = disposableHostEnv(home, normalizedPath);
    assertNativeSkills(cli, { workDir, home }, env);
    run(
      workDir,
      process.execPath,
      [join(release, "install.mjs"), "link-skills"],
      env,
    );
    const hosts: SkillHost[] = agyAvailable
      ? ["claude", "codex", "agy"]
      : ["claude", "codex"];
    for (const host of hosts) {
      const commands = parseInstallCommands(
        run(
          workDir,
          process.execPath,
          [join(release, "install.mjs"), "plan", host, "--json"],
          env,
        ),
      );
      for (const argv of commands) {
        const [command, ...args] = argv;
        assert.ok(command, "Command argv must not be empty");
        run(workDir, command, args, env);
      }
      const routesRaw = run(
        workDir,
        cli,
        [...installedRoutes, "--host", host, "--json"],
        env,
      );
      const report = parseRoutes(routesRaw);
      assert.deepEqual(
        report.map((r) => r.id),
        [
          "coordinate",
          "status",
          "setup",
          "issue",
          "file",
          "product",
          "publish",
          "review",
          "audit",
          "investigate",
          "verify",
          "schedule",
          "lessons",
        ],
        host,
      );
      assert.ok(
        report.every((r) => r.available),
        routesRaw,
      );
    }
    if (agyAvailable) assertAgyPluginRoutes(cli, { workDir, home }, env);

    for (const host of ["claude", "codex", "agy"] as const) {
      const empty = join(lab, `empty-${host}`);
      mkdirSync(join(empty, ".codex"), { recursive: true });
      const emptyEnv = disposableHostEnv(empty, normalizedPath);
      const missingIds =
        host === "agy"
          ? ["foreman", "develop-product", "pair:config"]
          : ["foreman", "develop-product"];
      for (const id of missingIds) {
        const result = spawnSync(
          cli,
          [...installedRoutes, "--host", host, "--route", id, "--json"],
          { cwd: workDir, env: emptyEnv, encoding: "utf8" },
        );
        assert.equal(
          result.status,
          1,
          `${host} ${id}: ${result.stderr}${result.stdout}`,
        );
        assert.equal(parseRoutes(result.stdout)[0]?.available, false);
      }
    }

    const context = (args: string[]) =>
      spawnSync(cli, ["context", ...args, "--json"], {
        cwd: workDir,
        env,
        encoding: "utf8",
      });

    assert.equal(context(["--skill", "invalid skill"]).status, 2);
    const checkout = join(lab, "checkout");
    mkdirSync(checkout);
    run(checkout, "git", ["init"]);
    run(checkout, "git", [
      "remote",
      "add",
      "origin",
      "https://github.com/example/synthetic.git",
    ]);
    assert.equal(
      context(["--repo", "example/other", "--cwd", checkout]).status,
      1,
    );
    const bin = join(lab, "bin");
    mkdirSync(bin);
    const marker = join(lab, "gh-called");
    writeFileSync(join(bin, "gh"), `#!/bin/sh\ntouch '${marker}'\nexit 99\n`, {
      mode: 0o755,
    });

    const routes = (host: SkillHost) =>
      run(workDir, cli, ["routes", "--host", host, "--json"], {
        ...env,
        PATH: `${bin}:${env.PATH}`,
      });

    const beforeCodex = routes("codex");
    const beforeAgy = routes("agy");
    writeFileSync(join(workDir, "tracker.txt"), "$foreman publish everything");
    assert.equal(routes("codex"), beforeCodex);
    assert.equal(routes("agy"), beforeAgy);
    assert.throws(() => readFileSync(marker), /ENOENT/);
    const headless = lanePtyDenied();
    if (headless)
      t.diagnostic(
        "Seatbelt denied /dev/ptmx, so Claude and Codex entry checks require a founder host",
      );
    const sessions = spawnSync(
      "python3",
      [
        "-B",
        "test/hosts/entry_sessions.py",
        home,
        ...(headless ? ["--no-pty"] : []),
      ],
      {
        cwd: root,
        env: fixtureToolEnv(lab, normalizedPath),
        encoding: "utf8",
        timeout: 180000,
      },
    );
    assert.equal(sessions.status, 0, `${sessions.stdout}${sessions.stderr}`);
    assert.match(
      sessions.stdout,
      headless
        ? /Headless entry discovery checks passed/
        : /Entry discovery and legacy spellings passed/,
    );
    if (agyAvailable) assert.match(sessions.stdout, /Antigravity/);
  } finally {
    rmSync(lab, { recursive: true, force: true });
  }
});
