import { lstatSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { jsonRecord, readJsonRecord } from "../../distribution/json.ts";
import { sha256File } from "../../packaging/homebrew.ts";
import { matching } from "../../packaging/json-fields.ts";
import { listRegularFiles } from "../../packaging/native-bundle.ts";
import { PublicFailure } from "./failure.ts";
import { compareVersions, type VersionPair } from "./versions.ts";

const MANIFEST = "prepared.json";
const SHA_RE = /^[0-9a-f]{40}$/;

interface Prepared {
  versions: VersionPair;
  headSha: string;
  /** The first commit of the loopback fixture, when the connected phase built it. */
  loopbackSha?: string;
}

/** Everything that only the loopback suite uses, apart from the release bundles. */
export interface LoopbackPaths {
  hosts: string;
  playwright: string;
  product: string;
  evidence: string;
}

export interface LoopbackArtifacts extends LoopbackPaths {
  headSha: string;
}

export interface Artifacts extends Omit<Prepared, "loopbackSha"> {
  gh: string;
  keys: string;
  repository: string;
  loopback?: LoopbackArtifacts;
}

export function artifactPaths(root: string) {
  return {
    gh: join(root, "gh"),
    keys: join(root, "keys"),
    repository: join(root, "repository.git"),
    loopback: {
      hosts: join(root, "e2e-hosts"),
      playwright: join(root, "playwright"),
      product: join(root, "loopback/origin.git"),
      evidence: join(root, "loopback/evidence.git"),
    },
  };
}

export const releaseAssets = (version: string) => {
  const native = `foreman-${version}-aarch64-apple-darwin.tar.gz`;
  const distribution = `foreman-distribution-${version}.tar.gz`;

  return {
    native,
    distribution,
    /** Every asset, in the order that `foreman upgrade` requests them. */
    all: [native, `${native}.sha256`, distribution, `${distribution}.sha256`],
  };
};

const inventory = (root: string) =>
  Object.fromEntries(
    listRegularFiles(root)
      .filter((path) => path !== MANIFEST)
      .map((path) => [path, sha256File(join(root, path))]),
  );

export function sealArtifacts(root: string, prepared: Prepared): void {
  writeFileSync(
    join(root, MANIFEST),
    JSON.stringify({ ...prepared, files: inventory(root) }, null, 2),
    { flag: "wx" },
  );
}

/** Refuses artifacts that differ in any file from what the connected phase sealed. */
export function openArtifacts(root: string): Artifacts {
  if (!lstatSync(root).isDirectory())
    throw new PublicFailure("The artifacts path must be a real directory");
  const manifest = readJsonRecord(join(root, MANIFEST));
  if (!isDeepStrictEqual(jsonRecord(manifest.files), inventory(root)))
    throw new PublicFailure("The prepared artifacts changed after sealing");
  const sealed = jsonRecord(manifest.versions);
  const semver = /^\d+\.\d+\.\d+$/;
  const versions = {
    previous: matching(sealed, "previous", semver),
    current: matching(sealed, "current", semver),
  };
  if (compareVersions(versions.previous, versions.current) >= 0)
    throw new PublicFailure("The prepared releases are not in upgrade order");

  const { loopback, ...paths } = artifactPaths(root);
  const headSha = matching(manifest, "headSha", SHA_RE);
  if (manifest.loopbackSha === undefined)
    return { versions, headSha, ...paths };
  const loopbackSha = matching(manifest, "loopbackSha", SHA_RE);

  return {
    versions,
    headSha,
    ...paths,
    loopback: { ...loopback, headSha: loopbackSha },
  };
}
