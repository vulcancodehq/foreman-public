import assert from "node:assert/strict";
import { test } from "node:test";
import {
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
