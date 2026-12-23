import assert from "node:assert/strict";
import {
  appendFileSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { parseArgs } from "node:util";
import {
  ROOT,
  run,
  verifiedReleaseIdentity,
  type Command,
} from "../release.ts";
import { readGitHub } from "./github-api.ts";
import type { ReleaseIdentity } from "./release-records.ts";

/** Trusts only the release key in `checkout`, never one supplied by the tag. */
export function verifySignedTag(
  checkout: string,
  tag: string,
  cmd: Command,
): ReleaseIdentity {
  const temp = mkdtempSync(join(tmpdir(), "foreman-release-signers-"));
  try {
    const pinned = join(checkout, ".github/release-signing.pub");
    const key = readFileSync(pinned, "utf8").trim();
    const signers = join(temp, "allowed-signers");
    writeFileSync(signers, `foreman-release namespaces="git" ${key}\n`);
    const trust = ["-c", `gpg.ssh.allowedSignersFile=${signers}`];

    return verifiedReleaseIdentity(checkout, tag, (file, args, cwd) =>
      cmd(file, file === "git" ? [...trust, ...args] : args, cwd),
    );
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}

/** Refuses a tag that GitHub no longer serves as the verified tag object. */
export function assertLiveTag(
  cmd: Command,
  tag: string,
  { tag_object_sha }: ReleaseIdentity,
): void {
  assert.partialDeepStrictEqual(
    readGitHub(cmd, `git/ref/tags/${tag}`).object,
    { type: "tag", sha: tag_object_sha },
    `Tag ${tag} on GitHub is not the verified signed tag`,
  );
}

if (import.meta.main) {
  try {
    const { values } = parseArgs({ options: { tag: { type: "string" } } });
    const { GITHUB_OUTPUT: output } = process.env;
    assert.ok(values.tag && output, "Expected --tag and GITHUB_OUTPUT");
    const identity = verifySignedTag(ROOT, values.tag, run);
    assertLiveTag(run, values.tag, identity);
    appendFileSync(output, `tree_sha=${identity.tree_sha}\n`);
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  }
}
