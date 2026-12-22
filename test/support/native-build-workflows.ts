import assert from "node:assert/strict";
import { parseDocument } from "yaml";
import { RELEASE_TARGETS } from "../../scripts/packaging/native-release.ts";

export function verifyBuildWorkflow(yaml: string, runners: string[]) {
  const workflow = parseDocument(yaml);
  assert.deepEqual(workflow.errors, []);
  assert.ok(yaml.includes("ref: refs/tags/${{ steps.release.outputs.tag }}"));
  assert.match(yaml, /test "\$out" = "\$bin \$VERSION"/);
  const uses = [...yaml.matchAll(/^\s*-?\s*uses:\s*([^\s#]+)/gm)];
  assert.ok(uses.length >= 4);
  for (const [, ref] of uses) assert.match(ref ?? "", /^[^@]+@[0-9a-f]{40}$/);
  assert.equal(workflow.getIn(["permissions", "contents"]), "read");
  assert.partialDeepStrictEqual(workflow.toJS(), {
    jobs: {
      build: {
        name: "build (${{ matrix.target }})",
        "runs-on": "${{ matrix.runs_on }}",
        permissions: { contents: "read" },
        strategy: {
          "fail-fast": false,
          matrix: {
            include: RELEASE_TARGETS.map((target, i) => ({
              target,
              runs_on: runners[i],
            })),
          },
        },
        steps: [
          {
            uses: "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9",
            with: {
              name: "native-${{ matrix.target }}",
              path: "dist-native/*",
              "retention-days": 1,
              "if-no-files-found": "error",
            },
          },
        ],
      },
    },
  });

  return workflow;
}
