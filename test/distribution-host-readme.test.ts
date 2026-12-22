import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { test } from "node:test";
import {
  agyReadme,
  codexReadme,
  type HostReadmeRow,
} from "../scripts/distribution/host-readme.ts";

const rows: HostReadmeRow[] = [
  { kind: "keep", text: "`$a` or `/a`" },
  { kind: "replace", name: "prefix", from: "/a", to: "$a", count: 2 },
];

test("host README rows apply in order and fail by name when a match count differs", () => {
  assert.equal(
    codexReadme("/a, /a, `$a` or `/a`", rows),
    "$a, $a, `$a` or `/a`",
  );
  for (const [source, row] of [
    ["/a, /a", /"keep `\$a` or `\/a`"/],
    ["/a, /a, `$a` or `/a`, `$a` or `/a`", /"keep `\$a` or `\/a`"/],
    ["/a, `$a` or `/a`", /"prefix"/],
    ["/a, /a, /a, `$a` or `/a`", /"prefix"/],
  ] as const)
    assert.throws(() => codexReadme(source, rows), row, source);
});

test("the committed Claude Code host README matches every Codex and Antigravity README row", () => {
  const claude = readFileSync(
    resolve(import.meta.dirname, "../packages/pair/hosts/claude/README.md"),
    "utf8",
  );
  const codex = codexReadme(claude);
  const agy = agyReadme(claude);
  assert.notEqual(codex, claude);
  assert.notEqual(agy, claude);
  assert.notEqual(agy, codex);
  assert.match(agy, /^# pair for Antigravity\n/);
  assert.match(agy, /agy plugin install <release>\/agy\/plugins\/pair/);
  assert.match(agy, /start an Antigravity session/);
  assert.doesNotMatch(agy, /\ba Antigravity\b/);
});
