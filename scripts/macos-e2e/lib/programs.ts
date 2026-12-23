import { join } from "node:path";
import { jsonRecord } from "../../distribution/json.ts";
import { sha256File } from "../../packaging/homebrew.ts";
import { text } from "../../packaging/json-fields.ts";
import { NATIVE_BINARIES } from "../../packaging/native-release.ts";
import type { Host } from "./host.ts";
import { HELPERS, LIBEXEC, PREFIX } from "./layout.ts";
import { releaseAssets } from "./prepared.ts";
import { runJson } from "./process.ts";

export type Digests = Readonly<Record<string, string>>;

const BUNDLED = [
  ...NATIVE_BINARIES.map((name) => `bin/${name}`),
  ...HELPERS.map(({ bundled }) => `share/foreman/libexec/${bundled}`),
];

export const installedDigests = (): Digests =>
  Object.fromEntries(
    [
      ...BUNDLED.map((path) => ({ name: path, file: join(PREFIX, path) })),
      ...HELPERS.map(({ step }) => ({ name: step, file: join(LIBEXEC, step) })),
    ].map(({ name, file }) => [name, sha256File(file)]),
  );

async function manifestDigests(host: Host, version: string): Promise<Digests> {
  const { native } = releaseAssets(version);
  const root = native.replace(/\.tar\.gz$/, "");
  const manifest = await runJson("/usr/bin/tar", [
    "-xOzf",
    join(host.gh, "releases", `v${version}`, native),
    `${root}/NATIVE-MANIFEST.json`,
  ]);
  const files = jsonRecord(manifest.files);

  return Object.fromEntries(
    BUNDLED.map((path) => [path, text(jsonRecord(files[path]), "sha256")]),
  );
}

/**
 * Names every installed program that differs from the release. An upgrade keeps a root helper whose
 * covered sources did not change, so a helper may hold the bytes of either synthetic release.
 */
export async function changedPrograms(
  host: Host,
  version: string,
): Promise<string[]> {
  const { previous, current } = host.artifacts.versions;
  const installed = installedDigests();
  const release = await manifestDigests(host, version);
  const either = [
    await manifestDigests(host, previous),
    await manifestDigests(host, current),
  ];

  return [
    ...BUNDLED.filter((path) => installed[path] !== release[path]),
    ...HELPERS.filter(
      ({ step, bundled }) =>
        !either.some(
          (digests) =>
            digests[`share/foreman/libexec/${bundled}`] === installed[step],
        ),
    ).map(({ step }) => step),
  ];
}
