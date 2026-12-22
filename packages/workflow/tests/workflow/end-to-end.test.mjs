import test from "node:test";
import assert from "node:assert/strict";
import {
  cpSync,
  mkdtempSync,
  readFileSync,
  writeFileSync,
  rmSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { resolve, join } from "node:path";
import { pathToFileURL } from "node:url";
import { embedStages } from "../../../../scripts/distribution/stages.ts";
import { MemoryAdapter } from "./fixtures/memory-adapter.mjs";
import {
  TESTED_CONTRACT,
  TESTED_SNAPSHOT_FORMAT,
  MIN_FOREMAN,
  probeForeman,
  runFile,
} from "../../skills/publish-backlog/scripts/lib/foreman.mjs";

const root = resolve(import.meta.dirname, "../..");

const read = (path) => JSON.parse(readFileSync(path, "utf8"));

const example = (name) =>
  read(join(root, `docs/contracts/examples/${name}/manifest.json`));

const fixture = (name) =>
  read(join(root, `tests/publish-backlog/fixtures/${name}-snapshot.json`));

async function harness(name, packageName, fault = null) {
  const dir = mkdtempSync(join(tmpdir(), "workflow-e2e-"));
  const skill = join(dir, "skills", packageName);
  cpSync(join(root, "skills"), join(dir, "skills"), { recursive: true });
  embedStages(join(dir, "skills"));
  const planning = join(dir, "planning");
  cpSync(join(root, "docs/contracts/examples", name), join(planning, name), {
    recursive: true,
  });
  const manifest = example(name);
  const manifestPath = join(planning, name, "manifest.json");
  const adapter = new MemoryAdapter(manifest, fixture(name), fault);
  const script =
    packageName === "develop-product"
      ? "stages/publish-backlog/scripts/publish-backlog.mjs"
      : "scripts/publish-backlog.mjs";
  const { main } = await import(pathToFileURL(join(skill, script)).href);
  const state = join(dir, "state");
  const reportPath = join(dir, "reviewed.json");
  const base = [
    "--manifest",
    manifestPath,
    "--planning-home",
    planning,
    "--repository",
    manifest.repository,
    "--state-dir",
    state,
    "--foreman",
    "foreman",
    "--gh",
    "gh",
    "--json",
  ];

  const call = async (action, { statePreview = false } = {}) => {
    const lines = [];
    const original = console.log;
    console.log = (...parts) => lines.push(parts.join(" "));
    try {
      const code = await main(
        [
          action,
          ...base.filter(
            (value, index) =>
              action !== "preview" ||
              statePreview ||
              (value !== "--state-dir" && base[index - 1] !== "--state-dir"),
          ),
          ...(action === "preview" ? [] : ["--reviewed", reportPath]),
        ],
        { run: adapter.run },
      );

      return { code, report: JSON.parse(lines.join("\n")) };
    } finally {
      console.log = original;
    }
  };

  return {
    dir,
    skill,
    planning,
    manifest,
    manifestPath,
    adapter,
    state,
    reportPath,
    call,
    cleanup: () => rmSync(dir, { recursive: true, force: true }),
  };
}

function checkFinal(h) {
  const { adapter, manifest } = h;
  const owned = [...adapter.issues.values()].filter(
    (issue) => issue.number >= 100,
  );
  assert.equal(owned.length, manifest.items.length);
  const byKey = new Map(
    manifest.items.map((item) => [
      item.key,
      owned.find((issue) => issue.title === item.title),
    ]),
  );
  for (const item of manifest.items) {
    const issue = byKey.get(item.key);
    assert.ok(issue, item.key);
    assert.ok(
      issue.body.includes(item.body),
      `${item.key} body and gates survive publication`,
    );
    assert.equal(
      issue.parent,
      item.parent ? byKey.get(item.parent).number : null,
    );
    assert.deepEqual(
      [...issue.blockers].sort(),
      (item.blocked_by ?? [])
        .map((edge) => (edge.key ? byKey.get(edge.key).number : edge.issue))
        .sort(),
    );
    assert.deepEqual(
      issue.labels.map((label) => label.name).sort(),
      item.labels.slice().sort(),
    );
  }
  const ownedNumbers = new Set(owned.map((issue) => issue.number));
  assert.ok(
    adapter.mutations.every(({ kind, target }) =>
      kind === "milestone"
        ? manifest.milestones.some((m) => m.title === target)
        : ownedNumbers.has(target),
    ),
  );
  assert.equal(
    adapter.mutations.filter((m) => m.kind === "issue").length,
    manifest.items.length,
  );
}

for (const packageName of ["publish-backlog", "develop-product"])
  for (const name of ["mobile", "web-b2b"]) {
    test(`${packageName} ${name}: preview, held creation, native verification, explicit release`, async () => {
      const h = await harness(name, packageName);
      try {
        const preview = await h.call("preview");
        assert.equal(preview.code, 0, JSON.stringify(preview.report));
        assert.equal(h.adapter.mutations.length, 0);
        writeFileSync(h.reportPath, JSON.stringify(preview.report));
        const applied = await h.call("apply");
        assert.equal(applied.code, 0, JSON.stringify(applied.report));
        assert.equal(applied.report.status, "held");
        assert.ok(
          [...h.adapter.issues.values()]
            .filter((i) => i.number >= 100)
            .every((i) => i.labels.some((l) => l.name === "foreman: hold")),
        );
        const beforeRefresh = h.adapter.mutations.length;
        const refreshed = await h.call("preview", { statePreview: true });
        assert.equal(refreshed.code, 0, JSON.stringify(refreshed.report));
        assert.deepEqual(refreshed.report.facts.marker_collisions, []);
        assert.equal(h.adapter.mutations.length, beforeRefresh);
        const verified = await h.call("verify");
        assert.equal(verified.code, 0, JSON.stringify(verified.report));
        assert.equal((await h.call("release")).code, 0);
        checkFinal(h);
        const count = h.adapter.mutations.length;
        for (const step of ["apply", "verify", "release"]) await h.call(step);
        assert.equal(h.adapter.mutations.length, count);
      } finally {
        h.cleanup();
      }
    });
  }

test("lost issue creation response is recovered by marker scan", async () => {
  const h = await harness("mobile", "publish-backlog", "lost-create");
  try {
    writeFileSync(
      h.reportPath,
      JSON.stringify((await h.call("preview")).report),
    );
    assert.equal((await h.call("apply")).code, 4);
    const resumed = await h.call("apply");
    assert.equal(resumed.code, 0, JSON.stringify(resumed.report));
    const verified = await h.call("verify");
    assert.equal(verified.code, 0, JSON.stringify(verified.report));
    assert.equal((await h.call("release")).code, 0);
    checkFinal(h);
  } finally {
    h.cleanup();
  }
});

test("partial native relations and release retry without duplicate mutation", async () => {
  for (const fault of ["lost-parent", "failed-blocker", "failed-release"]) {
    const h = await harness("web-b2b", "publish-backlog");
    try {
      writeFileSync(
        h.reportPath,
        JSON.stringify((await h.call("preview")).report),
      );
      const resumed = await h.call("apply");
      assert.equal(resumed.code, 0, JSON.stringify(resumed.report));
      h.adapter.fault = fault;
      if (fault === "failed-release") {
        const verified = await h.call("verify");
        assert.equal(verified.code, 0, JSON.stringify(verified.report));
      }
      const first = await h.call(
        fault === "failed-release" ? "release" : "verify",
      );
      assert.equal(first.code, 4, JSON.stringify(first.report));
      const verified = await h.call("verify");
      assert.equal(verified.code, 0, JSON.stringify(verified.report));
      assert.equal((await h.call("release")).code, 0);
      checkFinal(h);
      assert.equal(
        h.adapter.mutations.filter((m) => m.kind === "parent").length,
        h.manifest.items.filter((i) => i.parent).length,
      );
    } finally {
      h.cleanup();
    }
  }
});

test("human content edit refuses verification and release without removing holds", async () => {
  const h = await harness("mobile", "publish-backlog");
  try {
    writeFileSync(
      h.reportPath,
      JSON.stringify((await h.call("preview")).report),
    );
    const resumed = await h.call("apply");
    assert.equal(resumed.code, 0, JSON.stringify(resumed.report));
    h.adapter.issues.get(100).title += " edited";
    assert.notEqual((await h.call("verify")).code, 0);
    assert.notEqual((await h.call("release")).code, 0);
    assert.equal(
      h.adapter.mutations.filter((m) => m.kind === "release").length,
      0,
    );
    assert.ok(
      [...h.adapter.issues.values()]
        .filter((i) => i.number >= 100)
        .every((i) => i.labels.some((l) => l.name === "foreman: hold")),
    );
  } finally {
    h.cleanup();
  }
});

test("intentional hold survives release; both package previews agree", async () => {
  const standalone = await harness("mobile", "publish-backlog");
  const guided = await harness("mobile", "develop-product");
  try {
    for (const h of [standalone, guided]) {
      h.manifest.items
        .find((item) => item.key === "purchase")
        .labels.push("foreman: hold");
      writeFileSync(h.manifestPath, JSON.stringify(h.manifest));
    }
    const first = await standalone.call("preview");
    const second = await guided.call("preview");
    assert.equal(first.code, 0, JSON.stringify(first.report));
    assert.deepEqual(second, first);
    for (const h of [standalone, guided])
      writeFileSync(h.reportPath, JSON.stringify(first.report));
    for (const step of ["apply", "verify", "release"]) {
      const one = await standalone.call(step);
      const two = await guided.call(step);
      assert.equal(one.code, 0, JSON.stringify(one.report));
      assert.deepEqual(two, one);
    }
    checkFinal(standalone);
    checkFinal(guided);
    const purchase = [...standalone.adapter.issues.values()].find(
      (issue) => issue.title === "Offer and restore optional purchase",
    );
    assert.ok(purchase.labels.some((label) => label.name === "foreman: hold"));
    assert.equal(
      standalone.adapter.mutations.filter((m) => m.kind === "release").length,
      standalone.manifest.items.length - 1,
    );
  } finally {
    standalone.cleanup();
    guided.cleanup();
  }
});

test("recorded Foreman contract agrees with documented package", async () => {
  const skill = readFileSync(
    join(root, "skills/publish-backlog/SKILL.md"),
    "utf8",
  );
  for (const value of [
    "foreman --version --json",
    `contract ${TESTED_CONTRACT}`,
    `snapshot format ${TESTED_SNAPSHOT_FORMAT}`,
    `Foreman ${MIN_FOREMAN}`,
  ])
    assert.ok(skill.includes(value), value);
});

test(
  "installed Foreman validates final offline snapshots when FOREMAN_BIN is set",
  {
    skip:
      !process.env.FOREMAN_BIN &&
      "FOREMAN_BIN not set; real CLI contract verification unavailable",
  },
  async () => {
    const binary = process.env.FOREMAN_BIN;
    const probe = await probeForeman(binary);
    assert.equal(probe.status, "ok", probe.message);
    for (const name of ["mobile", "web-b2b"]) {
      const h = await harness(name, "publish-backlog");
      try {
        writeFileSync(
          h.reportPath,
          JSON.stringify((await h.call("preview")).report),
        );
        assert.equal((await h.call("apply")).code, 0);
        assert.equal((await h.call("verify")).code, 0);
        assert.equal((await h.call("release")).code, 0);
        const snapshot = h.adapter.snapshot();
        const snapshotPath = join(h.dir, "final-snapshot.json");
        const configPath = join(h.dir, "foreman.json");
        writeFileSync(snapshotPath, JSON.stringify(snapshot));
        writeFileSync(configPath, snapshot.config);
        const lint = await runFile(binary, [
          "lint",
          "--snapshot",
          snapshotPath,
          "--config",
          configPath,
          "--json",
        ]);
        assert.equal(lint.code, 0, `${name}: ${lint.stderr} ${lint.stdout}`);
        assert.deepEqual(
          JSON.parse(lint.stdout).findings.filter(
            (finding) => finding.severity === "error",
          ),
          [],
        );
      } finally {
        h.cleanup();
      }
    }
  },
);
