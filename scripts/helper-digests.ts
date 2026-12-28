import { createHash } from "node:crypto";
import * as fs from "node:fs";
import { basename, join } from "node:path";

export type HelperDigestConfig = {
  helpers: Record<string, { digestFile: string; covered: readonly string[] }>;
  guardedDirs: readonly string[];
  /** Sources in the guarded directories that no helper reaches, with the reason. */
  uncovered: Record<string, string>;
};

const ipc = "crates/foreman-ipc/src";
const hostConfig = "crates/foreman-host-config/src";
const protocol = "crates/foreman-protocol/src";

const pathTrust = [
  `${ipc}/error.rs`,
  `${ipc}/peer.rs`,
  `${ipc}/privilege/acl.rs`,
  `${ipc}/privilege/cred_drop.rs`,
  `${ipc}/privilege/dir_tree.rs`,
  `${ipc}/privilege/fs_trust.rs`,
  `${ipc}/privilege/mod.rs`,
  `${protocol}/fs.rs`,
  `${protocol}/types.rs`,
];

export const helperDigestConfig: HelperDigestConfig = {
  helpers: {
    "foreman-roles-helper": {
      digestFile: "crates/foreman-roles-helper/src/source_digest.rs",
      covered: [
        "crates/foreman-roles-helper/Cargo.toml",
        "crates/foreman-roles-helper/src/main.rs",
        `${hostConfig}/hosts.rs`,
        `${hostConfig}/lib.rs`,
        `${hostConfig}/models.rs`,
        `${hostConfig}/roles.rs`,
        `${ipc}/config.rs`,
        `${protocol}/models.rs`,
        ...pathTrust,
      ],
    },
    "foreman-rundir-helper": {
      digestFile: "crates/foreman-rundir-helper/src/source_digest.rs",
      covered: [
        "crates/foreman-rundir-helper/Cargo.toml",
        "crates/foreman-rundir-helper/src/main.rs",
        `${ipc}/daemon.rs`,
        `${ipc}/privilege/rundir.rs`,
        `${ipc}/privilege/rundir/flat_sockets.rs`,
        `${protocol}/sockets.rs`,
        ...pathTrust,
      ],
    },
  },
  guardedDirs: [
    "crates/foreman-roles-helper/src",
    "crates/foreman-rundir-helper/src",
    hostConfig,
    `${ipc}/privilege`,
  ],
  uncovered: {
    [`${hostConfig}/pair_config.rs`]: "Pair settings, which no helper reads",
    [`${hostConfig}/pair_config/files.rs`]:
      "Pair settings files, which no helper reads",
    [`${hostConfig}/providers.rs`]:
      "provider registry, not yet read by foreman-roles-helper",
    [`${ipc}/privilege/socket_bind.rs`]:
      "daemon socket binding, which no helper does",
  },
};

const digestRx = /^pub const SOURCE_DIGEST: &str = "([0-9a-f]{64})";$/m;

function gitBlobSha1(bytes: Buffer): string {
  return createHash("sha1")
    .update(`blob ${bytes.length}\0`)
    .update(bytes)
    .digest("hex");
}

/** SHA-256 of the sorted `<git blob SHA-1>  <path>` lines of the covered files. */
export function computeSourceDigest(
  root: string,
  covered: readonly string[],
): string {
  const lines = [...covered].sort().map((path) => {
    const file = join(root, path);
    if (!fs.lstatSync(file).isFile())
      throw new Error(`${path} is not a regular file`);

    return `${gitBlobSha1(fs.readFileSync(file))}  ${path}\n`;
  });

  return createHash("sha256").update(lines.join("")).digest("hex");
}

function unaccountedSources(
  root: string,
  config: HelperDigestConfig,
): string[] {
  const helpers = Object.values(config.helpers);
  const accounted = new Set([
    ...helpers.flatMap(({ digestFile, covered }) => [digestFile, ...covered]),
    ...Object.keys(config.uncovered),
  ]);

  return config.guardedDirs
    .flatMap((dir) =>
      fs
        .readdirSync(join(root, dir), { encoding: "utf8", recursive: true })
        .map((entry) => `${dir}/${entry}`),
    )
    .filter(
      (path) =>
        path.endsWith(".rs") &&
        basename(path) !== "tests.rs" &&
        !accounted.has(path),
    )
    .sort();
}

/** Returns one message per missing, stale or untracked helper source. */
export function helperDigestProblems(
  root: string,
  config: HelperDigestConfig = helperDigestConfig,
): string[] {
  const problems = unaccountedSources(root, config).map(
    (path) =>
      `${path} is not tracked by a helper digest; add it to a covered list or to \`uncovered\` in scripts/helper-digests.ts`,
  );
  for (const [helper, { digestFile, covered }] of Object.entries(
    config.helpers,
  )) {
    try {
      const expected = computeSourceDigest(root, covered);
      const embedded = digestRx.exec(
        fs.readFileSync(join(root, digestFile), "utf8"),
      )?.[1];
      if (embedded !== expected)
        problems.push(
          `${helper}: ${digestFile} embeds ${embedded ?? "no digest"}, but its covered sources hash to ${expected}; run \`node scripts/check-rust-invariants.ts --update-helper-digests\``,
        );
    } catch (error) {
      problems.push(
        `${helper}: ${error instanceof Error ? error.message : String(error)}`,
      );
    }
  }

  return problems;
}

/** Rewrites every embedded digest from the current sources. */
export function updateHelperDigests(
  root: string,
  config: HelperDigestConfig = helperDigestConfig,
): void {
  for (const { digestFile, covered } of Object.values(config.helpers)) {
    const digest = computeSourceDigest(root, covered);
    fs.writeFileSync(
      join(root, digestFile),
      `pub const SOURCE_DIGEST: &str = "${digest}";\n`,
    );
  }
}
