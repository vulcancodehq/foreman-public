import assert from "node:assert/strict";
import {
  mkdirSync,
  mkdtempSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import {
  computeSourceDigest,
  type HelperDigestConfig,
  helperDigestProblems,
  updateHelperDigests,
} from "../scripts/helper-digests.ts";

const config: HelperDigestConfig = {
  helpers: {
    helper: {
      digestFile: "helper/src/source_digest.rs",
      covered: ["shared/src/trust.rs", "helper/src/main.rs"],
    },
  },
  guardedDirs: ["helper/src", "shared/src"],
  uncovered: { "shared/src/other.rs": "not used by the helper" },
};

function fixture(t: { after: (fn: () => void) => void }) {
  const root = mkdtempSync(join(tmpdir(), "helper-digests-"));

  t.after(() => rmSync(root, { recursive: true, force: true }));

  const write = (path: string, contents: string) => {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), contents);
  };

  write("helper/src/main.rs", "fn main() {}\n");
  write("helper/src/tests.rs", "");
  write("shared/src/trust.rs", "hello\n");
  write("shared/src/other.rs", "");
  updateHelperDigests(root, config);

  return { root, write };
}

test("the digest hashes sorted Git blob lines, whatever the order of the list", (t) => {
  const { root } = fixture(t);
  const covered = config.helpers.helper?.covered ?? [];

  assert.equal(
    computeSourceDigest(root, covered),
    "e72f4668040b87179d803d813a6bcfe74f30982ea8abfa98547ed31769d01d50",
  );
  assert.equal(
    computeSourceDigest(root, covered.toReversed()),
    computeSourceDigest(root, covered),
  );
});

test("the helpers in this repository embed the digests of their tracked sources", () => {
  assert.deepEqual(helperDigestProblems(join(import.meta.dirname, "..")), []);
});

test("helper sources that drift, disappear or go untracked are reported", (t) => {
  const { root, write } = fixture(t);

  const problems = () => helperDigestProblems(root, config);

  assert.deepEqual(problems(), []);

  for (const path of ["helper/src/main.rs", "shared/src/trust.rs"]) {
    write(path, "changed\n");
    assert.equal(problems().length, 1, path);
    assert.match(problems()[0] ?? "", /--update-helper-digests/);
    updateHelperDigests(root, config);
    assert.deepEqual(problems(), [], path);
  }

  for (const path of ["shared/src/other.rs", "shared/src/nested/tests.rs"]) {
    write(path, "changed\n");
    assert.deepEqual(problems(), [], path);
  }

  write("shared/src/nested/added.rs", "");
  assert.equal(problems().length, 1);
  assert.match(problems()[0] ?? "", /shared\/src\/nested\/added\.rs/);
  rmSync(join(root, "shared/src/nested/added.rs"));

  write("helper/src/source_digest.rs", "");
  assert.equal(problems().length, 1);
  updateHelperDigests(root, config);

  rmSync(join(root, "shared/src/trust.rs"));
  assert.equal(problems().length, 1);
  symlinkSync("other.rs", join(root, "shared/src/trust.rs"));
  assert.equal(problems().length, 1);
});
