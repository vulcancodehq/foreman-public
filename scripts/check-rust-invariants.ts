import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import { dirname, isAbsolute, join, relative } from "node:path";
import { helperDigestProblems, updateHelperDigests } from "./helper-digests.ts";
import { SHIPPED_CARGO_PACKAGES } from "./packaging/notices-document.ts";
import {
  checkRustSourceBudget,
  isRustSourceBudget,
  shippedGraphRules,
  type RustSourceBudget,
} from "./rust-source-ratchets.ts";

type Diag = {
  crate: string;
  level: "error" | "warning";
  code: string;
  msg: string;
  loc: string;
};

type Budget = RustSourceBudget & {
  shared: Record<string, number>;
  platformDelta: Record<string, Record<string, number>>;
};

const root = join(import.meta.dirname, "..");
const cratesDir = fs.realpathSync(join(root, "crates"));
const budgetFile = join(root, "scripts/rust-lint-budget.json");
const clippyTargetDir = join(root, "target/clippy-invariants");
const tokioRx = /^tokio(?:[-_][a-z0-9_-]+)?\s+v\d/;

const zeroTokio = [
  ["foreman-cli"],
  ["foreman-roles-helper"],
  ["foreman-rundir-helper"],
  ["foreman-pane-bridge"],
  ["vps-observe"],
  ["pair-cli"],
  ["foreman-contract"],
  ["foreman-host-config"],
  ["foreman-harness"],
  ["foreman-ipc", "--no-default-features"],
] as const;

const banned: readonly [string, RegExp][] = [
  ['banned crate "aws-lc"', /^aws-lc(?:[-_][a-z0-9_-]+)?\s+v\d/],
  ['banned crate "rsa"', /^rsa\s+v\d/],
  [
    'banned crate "rustls-platform-verifier"',
    /^rustls-platform-verifier\s+v\d/,
  ],
  ['banned crate "reqwest v0.13"', /^reqwest\s+v0\.13(?:\.|\s|$)/],
  ['banned crate "openssl"', /^openssl(?:[-_][a-z0-9_-]+)?\s+v\d/],
];

const featureGateChecks: readonly (readonly string[])[] = [
  ["-p", "foreman-protocol", "--no-default-features"],
  ["-p", "foreman-host-config"],
  ["-p", "foreman-harness"],
  ["-p", "foreman-ipc", "--no-default-features"],
  ["-p", "foreman-runtime", "--no-default-features"],
  ["-p", "foreman-cli"],
  ["-p", "foreman-roles-helper"],
  ["-p", "foreman-rundir-helper"],
  ["-p", "foreman-pane-bridge"],
  ["-p", "vps-observe"],
  ["-p", "pair-cli"],
  ["-p", "foreman-contract"],
];

const strictLints = [
  "clippy::cognitive_complexity",
  "clippy::too_many_lines",
  "clippy::too_many_arguments",
  "clippy::unwrap_used",
  "clippy::expect_used",
  "clippy::panic",
  "clippy::struct_excessive_bools",
  "clippy::large_futures",
  "clippy::result_large_err",
] as const;

function isObj(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function isIntMap(v: unknown, nonNeg: boolean): v is Record<string, number> {
  return (
    isObj(v) &&
    Object.values(v).every(
      (n) =>
        typeof n === "number" && Number.isInteger(n) && (!nonNeg || n >= 0),
    )
  );
}

function isBudget(v: unknown): v is Budget {
  if (!isObj(v) || !isRustSourceBudget(v)) return false;
  if (!isIntMap(v.shared, true) || !isObj(v.platformDelta)) return false;
  const shared = v.shared;

  return Object.values(v.platformDelta).every(
    (d) =>
      isIntMap(d, false) &&
      Object.entries(d).every(([c, n]) => (shared[c] ?? 0) + n >= 0),
  );
}

function cargo(args: readonly string[], env?: NodeJS.ProcessEnv) {
  const res = spawnSync("cargo", args, {
    cwd: root,
    encoding: "utf8",
    maxBuffer: 1 << 30,
    env: env ? { ...process.env, ...env } : process.env,
  });
  if (res.error) throw res.error;

  return { ok: res.status === 0, stdout: res.stdout, stderr: res.stderr };
}

function checkTree(
  args: readonly string[],
  rules: readonly [string, RegExp][],
): boolean {
  const res = cargo(["tree", "--locked", "--prefix=none", ...args]);
  if (!res.ok) {
    console.error(`cargo tree ${args.join(" ")} failed:\n${res.stderr}`);

    return false;
  }
  const lines = res.stdout.split("\n");
  let ok = true;
  for (const [label, rx] of rules) {
    const hits = lines.filter((l) => rx.test(l));
    if (hits.length) {
      console.error(`${label}:\n${hits.join("\n")}`);
      ok = false;
    }
  }

  return ok;
}

function checkFeatureGates(): boolean {
  let ok = true;
  for (const checkArgs of featureGateChecks) {
    const res = cargo(["check", "--locked", ...checkArgs]);
    if (!res.ok) {
      console.error(
        `cargo check ${checkArgs.join(" ")} failed:\n${res.stderr}`,
      );
      ok = false;
    }
  }

  return ok;
}

function spanLoc(spans: unknown): string {
  if (!Array.isArray(spans) || spans.length === 0) return "<unknown>:0:0";
  const items: unknown[] = spans;
  const s: unknown =
    items.find((x) => isObj(x) && x.is_primary === true) ?? items[0];
  if (!isObj(s)) return "<unknown>:0:0";
  const f = typeof s.file_name === "string" ? s.file_name : "<unknown>";

  return `${f}:${typeof s.line_start === "number" ? s.line_start : 0}:${typeof s.column_start === "number" ? s.column_start : 0}`;
}

function diagCode(
  level: "error" | "warning",
  code: unknown,
): string | undefined {
  const s = isObj(code) && typeof code.code === "string" ? code.code : "";

  return level === "warning" && !s ? undefined : s || "error";
}

function workspaceCrate(p: Record<string, unknown>): string | undefined {
  if (p.reason !== "compiler-message" || typeof p.manifest_path !== "string")
    return;
  const dir = fs.existsSync(p.manifest_path)
    ? fs.realpathSync(dirname(p.manifest_path))
    : dirname(p.manifest_path);
  const crate = relative(cratesDir, dir);

  return crate && !crate.startsWith("..") && !isAbsolute(crate)
    ? crate
    : undefined;
}

function parseDiag(line: string): Diag | undefined {
  if (!line.startsWith("{")) return;
  const p: unknown = JSON.parse(line);
  if (!isObj(p) || !isObj(p.message)) return;
  const crate = workspaceCrate(p);
  const { level, message, code, spans } = p.message;
  if (!crate || typeof message !== "string") return;
  if (level !== "error" && level !== "warning") return;
  const resolved = diagCode(level, code);

  return resolved
    ? { crate, level, code: resolved, msg: message, loc: spanLoc(spans) }
    : undefined;
}

function runStrictClippy() {
  const run = (packages: readonly string[]) => {
    const res = cargo(
      [
        "clippy",
        "--locked",
        "--no-deps",
        ...packages,
        "--lib",
        "--bins",
        "--target-dir",
        clippyTargetDir,
        "--message-format=json",
        "--",
        ...strictLints.flatMap((l) => ["--force-warn", l]),
      ],
      { CARGO_INCREMENTAL: "0" },
    );
    const diags = res.stdout
      .split("\n")
      .map((l) => parseDiag(l.trim()))
      .filter((d): d is Diag => d !== undefined);

    return { ok: res.ok, stderr: res.stderr, diags };
  };

  const benchmarkPackage = "foreman-bench";
  const workspace = run(["--workspace", "--exclude", benchmarkPackage]);
  const benchmark = run(["-p", benchmarkPackage, "--features", "soak"]);
  const failures = [workspace, benchmark].filter(({ ok }) => !ok);

  return {
    ok: failures.length === 0,
    stderr: failures.map(({ stderr }) => stderr).join("\n"),
    diags: [
      ...workspace.diags,
      ...benchmark.diags.filter(
        ({ crate, level }) => crate === benchmarkPackage || level === "error",
      ),
    ],
  };
}

function sortRecord<T>(map: Record<string, T>): Record<string, T> {
  return Object.fromEntries(
    Object.entries(map).sort(([a], [b]) => a.localeCompare(b)),
  );
}

function effectiveBudget(
  budget: Budget,
  platform: string,
): Record<string, number> {
  const delta = budget.platformDelta[platform] ?? {};
  const crates = [
    ...new Set([...Object.keys(budget.shared), ...Object.keys(delta)]),
  ];
  const effective: Record<string, number> = {};
  for (const crate of crates) {
    const count = (budget.shared[crate] ?? 0) + (delta[crate] ?? 0);
    if (count > 0) effective[crate] = count;
  }

  return sortRecord(effective);
}

function lowerBudget(
  budget: Budget,
  counts: Map<string, number>,
  sourceCounts: RustSourceBudget,
): Budget {
  const platform = process.platform;
  const prevDelta = budget.platformDelta[platform] ?? {};
  const nextShared: Record<string, number> = {};
  const nextPlatDelta: Record<string, number> = {};
  const crates = [
    ...new Set([
      ...counts.keys(),
      ...Object.keys(budget.shared),
      ...Object.keys(prevDelta),
    ]),
  ];
  for (const crate of crates) {
    const actual = counts.get(crate) ?? 0;
    const d = prevDelta[crate] ?? 0;
    if (actual >= d) {
      if (actual - d > 0) nextShared[crate] = actual - d;
      if (d !== 0) nextPlatDelta[crate] = d;
    } else if (actual > 0) {
      nextPlatDelta[crate] = actual;
    }
  }
  const nextDelta = { ...budget.platformDelta };
  if (Object.keys(nextPlatDelta).length)
    nextDelta[platform] = sortRecord(nextPlatDelta);
  else delete nextDelta[platform];

  return {
    ...sourceCounts,
    shared: sortRecord(nextShared),
    platformDelta: sortRecord(nextDelta),
  };
}

function diffCounts(diags: readonly Diag[], expected: Record<string, number>) {
  const counts = new Map<string, number>();
  for (const d of diags)
    if (d.level === "warning")
      counts.set(d.crate, (counts.get(d.crate) ?? 0) + 1);
  const crates = [
    ...new Set([...counts.keys(), ...Object.keys(expected)]),
  ].sort((a, b) => a.localeCompare(b));

  return {
    counts,
    over: crates.filter((c) => (counts.get(c) ?? 0) > (expected[c] ?? 0)),
    under: crates.filter((c) => (counts.get(c) ?? 0) < (expected[c] ?? 0)),
  };
}

function reportOverCrates(
  diags: readonly Diag[],
  over: readonly string[],
  tally: { counts: Map<string, number>; expected: Record<string, number> },
): void {
  for (const d of diags.filter((x) => over.includes(x.crate)))
    console.error(`${d.loc}: ${d.level} ${d.code}: ${d.msg}`);
  for (const name of over)
    console.error(
      `${name}: ${tally.counts.get(name) ?? 0} warnings, budget ${tally.expected[name] ?? 0}; fix the new ones`,
    );
}

function reportUnderCrates(
  under: readonly string[],
  platform: string,
  strictUnder: boolean,
): boolean {
  if (under.length === 0) return false;
  const prefix = strictUnder ? "" : "note: ";
  console.error(
    `${prefix}${under.length} crate(s) under budget on ${platform} (${under.join(", ")}); lower it with \`pnpm lint:rust-budget\``,
  );

  return strictUnder;
}

function enforceBudget(
  update: boolean,
  budget: Budget,
  diags: readonly Diag[],
): boolean {
  const platform = process.platform;
  const expected = effectiveBudget(budget, platform);
  const { counts, over, under } = diffCounts(diags, expected);
  reportOverCrates(diags, over, { counts, expected });
  const source = checkRustSourceBudget(cratesDir, budget, update);
  const failed = over.length > 0 || source.over;
  if (update && !failed) {
    const next = lowerBudget(budget, counts, source.counts);
    fs.writeFileSync(budgetFile, `${JSON.stringify(next, null, 2)}\n`);

    return true;
  }
  const crateUnderFail = reportUnderCrates(
    under,
    platform,
    platform === "darwin",
  );

  return !failed && !source.under && !crateUnderFail;
}

function checkClippyAndSourceRatchets(update: boolean): boolean {
  const { ok, stderr, diags } = runStrictClippy();
  const errors = diags.filter((d) => d.level === "error");
  for (const d of errors) console.error(`${d.loc}: error ${d.code}: ${d.msg}`);
  if (!ok && !errors.length) console.error(stderr);
  if (!ok || errors.length) return false;
  const raw: unknown = JSON.parse(fs.readFileSync(budgetFile, "utf8"));
  if (!isBudget(raw)) {
    console.error(
      `${budgetFile} has invalid schema or negative integer counts`,
    );
    process.exit(2);
  }

  return enforceBudget(update, raw, diags);
}

function checkHelperDigests(): boolean {
  const problems = helperDigestProblems(root);
  for (const problem of problems) console.error(problem);

  return problems.length === 0;
}

const cliArgs = process.argv.slice(2);
const unknownArgs = cliArgs.filter(
  (arg) => arg !== "--update-budget" && arg !== "--update-helper-digests",
);
if (unknownArgs.length > 0) {
  console.error(
    `usage: node scripts/check-rust-invariants.ts [--update-budget | --update-helper-digests] (unknown: ${unknownArgs.join(", ")})`,
  );
  process.exit(2);
}
if (cliArgs.includes("--update-helper-digests")) {
  updateHelperDigests(root);
  process.exit(checkHelperDigests() ? 0 : 1);
}
const update = cliArgs.includes("--update-budget");
const results = [
  checkHelperDigests(),
  ...zeroTokio.map((t) =>
    checkTree(
      ["-e", "normal", "-p", ...t],
      [[`zero-Tokio violation (${t.join(" ")})`, tokioRx]],
    ),
  ),
  checkTree(["--workspace", "--target=all"], banned),
  checkTree(
    [
      "--target=all",
      "--edges=normal,build",
      "--format={p}|{f}",
      ...SHIPPED_CARGO_PACKAGES.flatMap((name) => ["-p", name]),
    ],
    shippedGraphRules,
  ),
  checkFeatureGates(),
  checkClippyAndSourceRatchets(update),
];
process.exitCode = results.every(Boolean) ? 0 : 1;
