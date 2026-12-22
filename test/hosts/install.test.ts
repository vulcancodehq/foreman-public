import assert from "node:assert/strict";
import {
  appendFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { join, resolve } from "node:path";
import { test } from "node:test";
import {
  generateDistribution,
  run,
} from "../../scripts/distribution/generate.ts";
import {
  AGY_PAIR_SKILLS,
  commitSecondHostMarker,
  createRepoFixture,
  disposableHostEnv,
  hasExecutable,
  isRecord,
  listRelativeRegularFiles,
  readJsonRecord,
} from "./support.ts";

const root = resolve(import.meta.dirname, "../..");

type Plan = { install: string[][]; rollback: string[][] };
type AgyPluginEntry = {
  name: string;
  enabled: boolean;
  path: string;
  skills: string[];
};
type AgyReleases = {
  lab: string;
  first: string;
  second: string;
  legacy: string;
  preAgy: string;
};

function parseStringMatrix(value: unknown): string[][] {
  assert.ok(Array.isArray(value));

  return value.map((argv: unknown) => {
    assert.ok(
      Array.isArray(argv) && argv.every((item) => typeof item === "string"),
    );

    return argv;
  });
}

function parsePlan(raw: string): Plan {
  const parsed: unknown = JSON.parse(raw);
  assert.ok(isRecord(parsed));

  return {
    install: parseStringMatrix(parsed.install),
    rollback: parseStringMatrix(parsed.rollback),
  };
}

function assertInstalledPairParity(
  host: "claude" | "codex" | "agy",
  release: string,
  installed: string,
): void {
  const receipt = readJsonRecord(join(release, "release.json"));
  assert.ok(isRecord(receipt.files));
  const prefix = `${host}/plugins/pair/`;
  const expected = Object.keys(receipt.files)
    .filter((p) => p.startsWith(prefix))
    .map((p) => p.slice(prefix.length))
    .sort();
  assert.ok(expected.length > 0, `No Pair files for ${host}`);
  if (host === "agy") {
    assert.deepEqual(listRelativeRegularFiles(installed), expected);
  }
  for (const rel of expected)
    assert.deepEqual(
      readFileSync(join(installed, rel)),
      readFileSync(join(release, `${prefix}${rel}`)),
      `${prefix}${rel}`,
    );
  assert.equal(existsSync(join(installed, "bin")), false);
  assert.equal(existsSync(join(installed, "config.schema.json")), true);
  const configEntry =
    host === "claude"
      ? join(installed, "commands/config.md")
      : join(installed, "skills/config/SKILL.md");
  assert.match(readFileSync(configEntry, "utf8"), /pair config show/);
}

function runCommands(
  home: string,
  commands: string[][],
  env: NodeJS.ProcessEnv,
): void {
  for (const argv of commands) {
    const [command, ...args] = argv;
    assert.ok(command, "Command argv must not be empty");
    run(home, command, args, env);
  }
}

function listAgyPlugins(
  home: string,
  env: NodeJS.ProcessEnv,
): AgyPluginEntry[] {
  const parsed: unknown = JSON.parse(
    run(home, "agy", ["plugin", "list", "--json"], env),
  );
  assert.ok(Array.isArray(parsed));

  return parsed.map((entry: unknown) => {
    assert.ok(isRecord(entry));
    assert.equal(typeof entry.name, "string");
    assert.equal(typeof entry.enabled, "boolean");
    assert.equal(typeof entry.path, "string");
    assert.ok(
      Array.isArray(entry.skills) &&
        entry.skills.every((item) => typeof item === "string"),
    );

    return {
      name: String(entry.name),
      enabled: Boolean(entry.enabled),
      path: String(entry.path),
      skills: entry.skills.map(String),
    };
  });
}

function validateAgyPlugin(
  home: string,
  pluginDir: string,
  env: NodeJS.ProcessEnv,
): void {
  const report: unknown = JSON.parse(
    run(
      home,
      "agy",
      ["plugin", "validate", "--strict", "--json", pluginDir],
      env,
    ),
  );
  assert.ok(isRecord(report));
  assert.equal(report.name, "pair");
  assert.equal(report.manifest, "plugin.json");
  assert.ok(isRecord(report.components));
  assert.equal(report.components.skills, AGY_PAIR_SKILLS.length);
  const findings = Array.isArray(report.findings) ? report.findings : [];
  assert.deepEqual(
    findings.filter(
      (item) =>
        isRecord(item) &&
        (item.severity === "error" || item.severity === "warning"),
    ),
    [],
  );
}

function readAgyPairEnabled(home: string): unknown {
  const config = readJsonRecord(join(home, ".gemini/config/config.json"));
  assert.ok(isRecord(config.plugins));
  assert.ok(isRecord(config.plugins.pair));

  return config.plugins.pair.enabled;
}

function planFor(
  home: string,
  env: NodeJS.ProcessEnv,
  {
    host,
    release,
    previous,
  }: {
    host: "claude" | "codex" | "agy";
    release: string;
    previous?: string;
  },
): Plan {
  return parsePlan(
    run(
      home,
      process.execPath,
      [
        join(release, "install.mjs"),
        "plan",
        host,
        ...(previous ? ["--previous", previous] : []),
        "--json",
      ],
      env,
    ),
  );
}

function verifyAgyInstalled(
  home: string,
  env: NodeJS.ProcessEnv,
  expected: { release: string; enabled: boolean },
): string {
  const installed = join(home, ".gemini/config/plugins/pair");
  const listed = listAgyPlugins(home, env);
  assert.equal(listed.length, 1);
  const [entry] = listed;
  assert.ok(entry);
  assert.equal(entry.name, "pair");
  assert.equal(entry.enabled, expected.enabled);
  assert.equal(realpathSync(entry.path), realpathSync(installed));
  assert.deepEqual([...entry.skills].sort(), [...AGY_PAIR_SKILLS]);
  assertInstalledPairParity("agy", expected.release, installed);

  return installed;
}

function verifyAgyRollbacks(
  home: string,
  env: NodeJS.ProcessEnv,
  releases: AgyReleases,
): void {
  const installed = join(home, ".gemini/config/plugins/pair");
  const upgradePlan = planFor(home, env, {
    host: "agy",
    release: releases.second,
    previous: releases.first,
  });
  assert.deepEqual(upgradePlan.rollback, [
    ["agy", "plugin", "install", join(releases.first, "agy/plugins/pair")],
  ]);
  run(home, "agy", ["plugin", "disable", "pair"], env);
  runCommands(home, upgradePlan.rollback, env);
  assert.equal(readAgyPairEnabled(home), false);
  verifyAgyInstalled(home, env, { release: releases.first, enabled: false });
  assert.doesNotMatch(
    readFileSync(join(installed, "skills/status/SKILL.md"), "utf8"),
    /Disposable second release marker\./,
  );
  run(home, "agy", ["plugin", "enable", "pair"], env);
  verifyAgyInstalled(home, env, { release: releases.first, enabled: true });

  for (const previous of [releases.legacy, releases.preAgy]) {
    const cutoverPlan = planFor(home, env, {
      host: "agy",
      release: releases.second,
      previous,
    });
    assert.deepEqual(cutoverPlan.install, [
      ["agy", "plugin", "install", join(releases.second, "agy/plugins/pair")],
    ]);
    assert.deepEqual(cutoverPlan.rollback, [
      ["agy", "plugin", "uninstall", "pair"],
    ]);
    runCommands(home, cutoverPlan.install, env);
    verifyAgyInstalled(home, env, { release: releases.second, enabled: true });
    runCommands(home, cutoverPlan.rollback, env);
    assert.deepEqual(listAgyPlugins(home, env), []);
    assert.equal(existsSync(installed), false);
  }
}

function runAgyInstallLifecycle(releases: AgyReleases): void {
  const home = join(releases.lab, "agy");
  mkdirSync(home, { recursive: true });
  const env: NodeJS.ProcessEnv = {
    ...disposableHostEnv(home),
    HTTP_PROXY: "http://127.0.0.1:1",
    HTTPS_PROXY: "http://127.0.0.1:1",
    NO_PROXY: "127.0.0.1,localhost,::1",
  };
  run(home, "agy", ["--version"], env);
  validateAgyPlugin(home, join(releases.first, "agy/plugins/pair"), env);
  validateAgyPlugin(home, join(releases.second, "agy/plugins/pair"), env);

  const initialPlan = planFor(home, env, {
    host: "agy",
    release: releases.first,
  });
  assert.deepEqual(initialPlan.install, [
    ["agy", "plugin", "install", join(releases.first, "agy/plugins/pair")],
  ]);
  assert.deepEqual(initialPlan.rollback, []);
  runCommands(home, initialPlan.install, env);
  verifyAgyInstalled(home, env, { release: releases.first, enabled: true });

  run(home, "agy", ["plugin", "disable", "pair"], env);
  assert.equal(readAgyPairEnabled(home), false);
  const upgradePlan = planFor(home, env, {
    host: "agy",
    release: releases.second,
    previous: releases.first,
  });
  assert.deepEqual(upgradePlan.install, [
    ["agy", "plugin", "install", join(releases.second, "agy/plugins/pair")],
  ]);
  runCommands(home, upgradePlan.install, env);
  assert.equal(readAgyPairEnabled(home), false);
  const installed = verifyAgyInstalled(home, env, {
    release: releases.second,
    enabled: false,
  });
  assert.match(
    readFileSync(join(installed, "skills/status/SKILL.md"), "utf8"),
    /Disposable second release marker\./,
  );
  run(home, "agy", ["plugin", "enable", "pair"], env);

  const cached = join(installed, "skills/implement/SKILL.md");
  assert.notEqual(
    realpathSync(cached),
    realpathSync(
      join(releases.second, "agy/plugins/pair/skills/implement/SKILL.md"),
    ),
  );
  appendFileSync(cached, "\n<!-- stale cached Pair -->\n");
  mkdirSync(join(installed, "skills/stale"), { recursive: true });
  writeFileSync(join(installed, "skills/stale/SKILL.md"), "stale\n");
  runCommands(
    home,
    planFor(home, env, {
      host: "agy",
      release: releases.second,
      previous: releases.second,
    }).install,
    env,
  );
  verifyAgyInstalled(home, env, { release: releases.second, enabled: true });
  run(
    home,
    process.execPath,
    [join(releases.second, "install.mjs"), "verify"],
    env,
  );

  verifyAgyRollbacks(home, env, releases);
}

function buildPreAgyReleases(
  lab: string,
  first: string,
): { legacy: string; preAgy: string; pairVersion: string } {
  const original = readJsonRecord(join(first, "release.json"));
  assert.ok(isRecord(original.source));
  assert.ok(isRecord(original.components));
  assert.ok(isRecord(original.components.pair));
  assert.ok(isRecord(original.components.pair.hosts));
  assert.ok(isRecord(original.files));
  const legacyFiles = Object.fromEntries(
    Object.entries(original.files).filter(([p]) => !p.startsWith("agy/")),
  );
  const legacy = join(lab, "legacy");
  cpSync(first, legacy, { recursive: true });
  rmSync(join(legacy, "agy"), { recursive: true, force: true });
  writeFileSync(
    join(legacy, "release.json"),
    JSON.stringify({
      format: 1,
      commit: original.source.commit,
      files: legacyFiles,
    }),
  );
  const preAgy = join(lab, "pre-agy");
  cpSync(first, preAgy, { recursive: true });
  rmSync(join(preAgy, "agy"), { recursive: true, force: true });
  const preAgyHosts = Object.fromEntries(
    Object.entries(original.components.pair.hosts).filter(
      ([key]) => key !== "agy",
    ),
  );
  writeFileSync(
    join(preAgy, "release.json"),
    JSON.stringify({
      ...original,
      components: {
        ...original.components,
        pair: { ...original.components.pair, hosts: preAgyHosts },
      },
      files: legacyFiles,
    }),
  );

  return {
    legacy,
    preAgy,
    pairVersion: String(original.components.pair.version),
  };
}

function legacyCutoverCommands(
  host: "claude" | "codex",
  { rollback }: Plan,
): Plan {
  const scope = host === "claude" ? ["--scope", "user"] : [];
  assert.deepEqual(rollback.slice(0, 2), [
    [
      host,
      "plugin",
      host === "claude" ? "uninstall" : "remove",
      "pair@vulcancode-local",
      ...scope,
      ...(host === "claude" ? ["--keep-data"] : []),
    ],
    [host, "plugin", "marketplace", "remove", "vulcancode-local", ...scope],
  ]);

  return { install: rollback.slice(2), rollback };
}

test("pinned hosts install, replace, repair cached content, roll back, and cut over legacy releases in disposable homes", (t) => {
  const f = createRepoFixture(root);
  try {
    const first = generateDistribution({
      source: f.source,
      destination: join(f.lab, "A"),
    });
    commitSecondHostMarker(f.source);
    const second = generateDistribution({
      source: f.source,
      destination: join(f.lab, "B"),
    });
    const { legacy, preAgy, pairVersion } = buildPreAgyReleases(f.lab, first);

    for (const host of ["claude", "codex"] as const)
      for (const cutover of [false, true]) {
        const home = join(f.lab, `${host}-${cutover}`);
        mkdirSync(join(home, ".codex"), { recursive: true });
        const env = disposableHostEnv(home);
        run(home, host, ["--version"], env);
        const sequence = cutover
          ? [legacy, second, second, second, legacy]
          : [first, second, second, second, first];
        const legacyPlan = cutover
          ? legacyCutoverCommands(
              host,
              planFor(home, env, { host, release: second, previous: legacy }),
            )
          : null;
        let installed = "";
        for (const [index, release] of sequence.entries()) {
          if (index > 0 && release === sequence[index - 1]) {
            const cached = join(installed, "skills/implement/SKILL.md");
            assert.notEqual(
              realpathSync(cached),
              realpathSync(
                join(release, host, "plugins/pair/skills/implement/SKILL.md"),
              ),
            );
            appendFileSync(cached, "\n<!-- stale cached Pair -->\n");
          }
          let commands: string[][];
          if (index === 0 && legacyPlan) commands = legacyPlan.install;
          else if (index === sequence.length - 1 && legacyPlan)
            commands = legacyPlan.rollback;
          else {
            const plan = planFor(home, env, {
              host,
              release,
              previous: sequence[index - 1],
            });
            commands = index === 3 ? plan.rollback : plan.install;
          }
          runCommands(home, commands, env);
          if (host === "codex") {
            const config = readFileSync(
              join(home, ".codex/config.toml"),
              "utf8",
            );
            assert.ok(
              config.includes(
                `source = ${JSON.stringify(join(release, host))}`,
              ),
            );
            assert.ok(
              config.includes(
                '[plugins."pair@vulcancode-local"]\nenabled = true',
              ),
            );
            installed = join(
              home,
              ".codex/plugins/cache/vulcancode-local/pair",
              pairVersion,
            );
          } else {
            const known = readJsonRecord(
              join(home, ".claude/plugins/known_marketplaces.json"),
            );
            const marketplace = known["vulcancode-local"];
            assert.ok(isRecord(marketplace) && isRecord(marketplace.source));
            assert.equal(
              realpathSync(String(marketplace.source.path)),
              join(release, host),
            );
            const settings = readJsonRecord(
              join(home, ".claude/settings.json"),
            );
            assert.ok(isRecord(settings.enabledPlugins));
            assert.equal(
              settings.enabledPlugins["pair@vulcancode-local"],
              true,
            );
            const installedPlugins = readJsonRecord(
              join(home, ".claude/plugins/installed_plugins.json"),
            );
            assert.ok(isRecord(installedPlugins.plugins));
            const entries = installedPlugins.plugins["pair@vulcancode-local"];
            assert.ok(Array.isArray(entries) && isRecord(entries[0]));
            installed = String(entries[0].installPath);
          }
          assertInstalledPairParity(host, release, installed);
        }
      }

    if (hasExecutable("agy")) {
      runAgyInstallLifecycle({ lab: f.lab, first, second, legacy, preAgy });
    } else {
      t.diagnostic("agy not found on PATH; skipping real agy install checks");
    }

    const home = join(f.lab, "skills-home");
    mkdirSync(join(home, ".agents/skills/mine"), { recursive: true });
    mkdirSync(join(home, ".claude/skills/x"), { recursive: true });
    mkdirSync(join(home, ".gemini/config/skills/y"), { recursive: true });
    writeFileSync(join(home, ".agents/skills/mine/SKILL.md"), "mine");
    writeFileSync(join(home, ".claude/skills/x/SKILL.md"), "x");
    writeFileSync(join(home, ".gemini/config/skills/y/SKILL.md"), "y");
    const env = disposableHostEnv(home);
    for (const release of [first, second, first]) {
      run(
        home,
        process.execPath,
        [join(release, "install.mjs"), "link-skills"],
        env,
      );
      assert.equal(
        realpathSync(join(home, ".agents/skills/plan-release")),
        join(release, "skills/plan-release"),
      );
      assert.equal(
        readFileSync(join(home, ".agents/skills/mine/SKILL.md"), "utf8"),
        "mine",
      );
      assert.equal(
        readFileSync(join(home, ".claude/skills/x/SKILL.md"), "utf8"),
        "x",
      );
      assert.equal(
        readFileSync(join(home, ".gemini/config/skills/y/SKILL.md"), "utf8"),
        "y",
      );
    }
  } finally {
    rmSync(f.lab, { recursive: true, force: true });
  }
});
