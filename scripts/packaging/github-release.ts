import assert from "node:assert/strict";
import { lstatSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { jsonRecord } from "../distribution/json.ts";
import type { Command } from "../release.ts";
import { readGitHub, readGitHubIfPresent } from "./github-api.ts";
import { DEFAULT_REPO, sha256File } from "./homebrew.ts";
import {
  matching,
  oneOf,
  positiveInteger,
  rows,
  type Fields,
} from "./json-fields.ts";
import {
  releaseAssetNames,
  type ReleaseAssetRecord,
} from "./release-records.ts";

export interface ReleaseAsset {
  id: number;
  name: string;
  state: unknown;
  size: unknown;
  sha256: string | null;
}

export interface Release {
  id: number;
  tag: string;
  draft: boolean;
  prerelease: boolean;
  immutable: boolean;
  published_at: string | null;
  assets: ReleaseAsset[];
}

export interface AssetBytes {
  size: number;
  sha256: string;
}

const PROJECTION =
  "{id, tag_name, draft, prerelease, immutable, published_at, assets: [.assets[] | {id, name, state, size, digest}]}";

function parseAsset(asset: Fields): ReleaseAsset {
  return {
    id: positiveInteger(asset, "id"),
    name: matching(asset, "name", /./),
    state: asset.state,
    size: asset.size,
    sha256:
      asset.digest === null
        ? null
        : matching(asset, "digest", /^sha256:[0-9a-f]{64}$/).slice(7),
  };
}

function parseRelease(release: Fields): Release {
  const boolean = [true, false] as const;

  return {
    id: positiveInteger(release, "id"),
    tag: matching(release, "tag_name", /./),
    draft: oneOf(release, "draft", boolean),
    prerelease: oneOf(release, "prerelease", boolean),
    immutable: oneOf(release, "immutable", boolean),
    published_at:
      release.published_at === null
        ? null
        : matching(release, "published_at", /./),
    assets: rows(release, "assets").map(parseAsset),
  };
}

export function findRelease(cmd: Command, tag: string): Release | null {
  let release: Release | null = null;
  // The tag lookup sees published releases only. Listing with push access also
  // sees drafts left by an interrupted publication.
  const projection = `{count: length, releases: [.[] | select(.tag_name == ${JSON.stringify(tag)}) | ${PROJECTION}]}`;
  for (let page = 1; ; page++) {
    const listing = readGitHub(
      cmd,
      `releases?per_page=100&page=${page}`,
      projection,
    );
    const { count } = listing;
    assert.ok(typeof count === "number", "Invalid GitHub release page");
    for (const match of rows(listing, "releases")) {
      assert.ok(!release, `Multiple GitHub releases use ${tag}`);
      release = parseRelease(match);
    }
    if (count < 100) return release;
  }
}

export const releaseById = (cmd: Command, id: number): Release =>
  parseRelease(readGitHub(cmd, `releases/${id}`, PROJECTION));

export function latestRelease(cmd: Command): Release | null {
  const latest = readGitHubIfPresent(cmd, "releases/latest", PROJECTION);

  return latest && parseRelease(jsonRecord(latest));
}

export function measureAsset(path: string): AssetBytes {
  const stat = lstatSync(path);
  assert.ok(
    stat.isFile() && stat.size > 0,
    `Expected a nonempty regular file for ${basename(path)}`,
  );

  return { size: stat.size, sha256: sha256File(path) };
}

const isUploaded = ({ state, size }: ReleaseAsset) =>
  state === "uploaded" && typeof size === "number" && size > 0;

/** Pairs each expected file with its uploaded asset, refusing any other inventory or bytes. */
export function matchAssets(
  release: Pick<Release, "tag" | "assets">,
  expected: ReadonlyMap<string, AssetBytes>,
): ReleaseAssetRecord[] {
  const { tag } = release;
  assertInventory(release, [...expected.keys()]);

  return release.assets
    .map(({ name, id, size, sha256 }) => {
      const bytes = expected.get(name);
      assert.ok(
        bytes &&
          size === bytes.size &&
          (sha256 === null || sha256 === bytes.sha256),
        `Release asset ${name} on ${tag} differs from the expected bytes`,
      );

      return { name, id, size: bytes.size, sha256: bytes.sha256 };
    })
    .sort((a, b) => (a.name < b.name ? -1 : 1));
}

function assertInventory(
  { tag, assets }: Pick<Release, "tag" | "assets">,
  expected: readonly string[],
): void {
  assert.ok(
    assets.every(isUploaded),
    `Asset inventory of ${tag} contains incomplete uploads`,
  );
  assert.deepEqual(
    assets.map(({ name }) => name).sort(),
    [...expected].sort(),
    `Asset inventory of ${tag} differs from the expected release assets`,
  );
}

/** Downloads assets into a temporary directory and measures only regular files. */
export function downloadAssets(
  cmd: Command,
  tag: string,
  names: readonly string[],
): Map<string, AssetBytes> {
  const directory = mkdtempSync(join(tmpdir(), "foreman-release-assets-"));
  try {
    cmd("gh", [
      "release",
      "download",
      tag,
      "--repo",
      DEFAULT_REPO,
      "--dir",
      directory,
      ...names.flatMap((name) => ["--pattern", name]),
    ]);

    return new Map(
      names.map((name) => [name, measureAsset(join(directory, name))]),
    );
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}

/** Requires the complete 11-asset inventory, hashing any asset GitHub reports without a digest. */
export function measureRelease(
  cmd: Command,
  release: Release,
): ReleaseAssetRecord[] {
  const { tag, assets } = release;
  const { native, distribution } = releaseAssetNames(tag.slice(1));
  assertInventory(release, [...native, ...distribution]);
  const unhashed = assets
    .filter(({ sha256 }) => sha256 === null)
    .map(({ name }) => name);
  const downloads = unhashed.length
    ? downloadAssets(cmd, tag, unhashed)
    : new Map<string, AssetBytes>();
  const expected = new Map(
    assets.map(({ name, size, sha256 }) => [
      name,
      downloads.get(name) ?? { size: Number(size), sha256: sha256 ?? "" },
    ]),
  );

  return matchAssets(release, expected);
}
