import test from "node:test";
import assert from "node:assert/strict";
import { probeForeman } from "../../skills/publish-backlog/scripts/lib/foreman.mjs";

const reported = (fields = {}) => ({
  code: 0,
  stdout: JSON.stringify({
    version: "0.61.0",
    contract: 2,
    snapshotFormats: [1],
    ...fields,
  }),
});

const accepted = (version) => ({
  status: "ok",
  version,
  contract: 2,
  snapshot_format: 1,
});

test("one JSON version probe requires contract 2, snapshot format 1 and Foreman 0.61.0 or later", async () => {
  for (const [response, expected] of [
    [reported(), accepted("0.61.0")],
    [
      reported({ version: "0.100.0", snapshotFormats: [2, 1] }),
      accepted("0.100.0"),
    ],
    [reported({ version: "1.0.0" }), accepted("1.0.0")],
    [
      reported({ version: "0.60.9" }),
      { status: "incompatible", version: "0.60.9" },
    ],
    [reported({ contract: 3 }), { status: "incompatible", contract: 3 }],
    [reported({ snapshotFormats: [2] }), { status: "incompatible" }],
    [reported({ snapshotFormats: [] }), { status: "incompatible" }],
    [reported({ snapshotFormats: undefined }), { status: "incompatible" }],
    [reported({ snapshotFormats: [1, "2"] }), { status: "incompatible" }],
    [reported({ snapshotFormats: "1" }), { status: "incompatible" }],
    [reported({ version: "latest" }), { status: "incompatible" }],
    [reported({ contract: undefined }), { status: "incompatible" }],
    [
      { code: 0, stdout: "foreman 0.61.0 (contract 2, snapshot format 1)" },
      { status: "incompatible" },
    ],
    [{ code: 0, stdout: "[]" }, { status: "incompatible" }],
    [
      { code: 2, stdout: "", stderr: "foreman: --version must be used alone" },
      { status: "missing" },
    ],
    [{ code: "ENOENT", error: { code: "ENOENT" } }, { status: "missing" }],
  ]) {
    const calls = [];
    const result = await probeForeman("foreman", async (_binary, args) => {
      calls.push(args);

      return response;
    });
    const row = JSON.stringify(response);
    assert.deepEqual(calls, [["--version", "--json"]], row);
    if (expected.status === "ok") assert.deepEqual(result, expected, row);
    else {
      for (const [key, value] of Object.entries(expected))
        assert.equal(result[key], value, `${row}: ${key}`);
      assert.ok(result.message, row);
    }
  }
});
