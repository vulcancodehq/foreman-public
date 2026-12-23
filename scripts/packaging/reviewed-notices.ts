import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { lstatSync, readFileSync, realpathSync } from "node:fs";
import { isAbsolute, join, relative, resolve } from "node:path";
import { readJsonRecord } from "../distribution/json.ts";
import { positiveInteger, rows, text } from "./json-fields.ts";

export interface LockedCrate {
  name: string;
  version: string;
  checksum: string;
}

export interface UpstreamText {
  url: string;
  text: string;
}

export interface UpstreamLicense extends LockedCrate {
  commit: string;
  files: UpstreamText[];
}

export interface SourceNotice extends LockedCrate {
  files: {
    path: string;
    sha256: string;
    firstLine: number;
    lastLine: number;
  }[];
}

export interface ReviewedLicenseFile extends LockedCrate {
  path: string;
  sha256: string;
}

export interface LibraryComponent {
  name: string;
  version: string;
  license: string;
  files: UpstreamText[];
}

export interface ReviewedNotices {
  upstreamLicenses: UpstreamLicense[];
  sourceNotices: SourceNotice[];
  licenseFiles: ReviewedLicenseFile[];
  rustLibrary: {
    channel: string;
    copyrightLibrarySha256: string;
    components: LibraryComponent[];
  };
}

type Fields = Record<string, unknown>;

export function sha256(content: string | Uint8Array): string {
  return createHash("sha256").update(content).digest("hex");
}

export function decodeUtf8(bytes: Uint8Array): string {
  return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
}

/** `root` must be a real path: any symlink below it is refused. */
export function readContained(root: string, path: string): Buffer {
  const absolute = resolve(root, path);
  const inside = relative(root, absolute);
  assert.ok(
    !isAbsolute(path) && inside !== "" && !inside.startsWith(".."),
    `Path escapes ${root}: ${path}`,
  );
  const stat = lstatSync(absolute, { throwIfNoEntry: false });
  assert.ok(
    stat?.isFile() && realpathSync(absolute) === absolute,
    `Expected a regular file: ${absolute}`,
  );

  return readFileSync(absolute);
}

export function readPinned(
  root: string,
  { path, sha256: expected }: { path: string; sha256: string },
): string {
  const bytes = readContained(root, path);
  assert.equal(
    sha256(bytes),
    expected,
    `${join(root, path)} differs from its reviewed SHA-256`,
  );

  return decodeUtf8(bytes);
}

/** Normalizes line endings and the end of a notice; refuses an empty one. */
export function noticeText(content: string, source: string): string {
  const normalized = content.replaceAll("\r\n", "\n").trimEnd();
  assert.ok(normalized, `Empty file: ${source}`);

  return normalized;
}

/** Refuses a crate that is reviewed only at another version or checksum. */
export function findReviewed<T extends LockedCrate>(
  entries: readonly T[],
  crate: LockedCrate,
): T | undefined {
  const named = entries.filter(({ name }) => name === crate.name);
  const entry = named.find(
    ({ version, checksum }) =>
      version === crate.version && checksum === crate.checksum,
  );
  assert.ok(
    entry !== undefined || named.length === 0,
    `${crate.name}@${crate.version} (${crate.checksum}) differs from the reviewed ${named.map(({ version, checksum }) => `${version} (${checksum})`).join(", ")}`,
  );

  return entry;
}

function lockedCrate(record: Fields): LockedCrate {
  return {
    name: text(record, "name"),
    version: text(record, "version"),
    checksum: text(record, "checksum"),
  };
}

function pinnedFile(record: Fields) {
  return { path: text(record, "path"), sha256: text(record, "sha256") };
}

export function loadReviewedNotices(directory: string): ReviewedNotices {
  const root = realpathSync(directory);
  const reviewed = readJsonRecord(join(root, "reviewed.json"));

  const upstream = (record: Fields): UpstreamText[] =>
    rows(record, "files").map((file) => {
      const pinned = pinnedFile(file);

      return {
        url: text(file, "url"),
        text: noticeText(readPinned(root, pinned), pinned.path),
      };
    });

  const [library] = rows({ library: [reviewed.rustLibrary] }, "library");
  assert.ok(library);

  return {
    upstreamLicenses: rows(reviewed, "upstreamLicenses").map((record) => ({
      ...lockedCrate(record),
      commit: text(record, "commit"),
      files: upstream(record),
    })),
    sourceNotices: rows(reviewed, "sourceNotices").map((record) => ({
      ...lockedCrate(record),
      files: rows(record, "files").map((file) => ({
        ...pinnedFile(file),
        firstLine: positiveInteger(file, "firstLine"),
        lastLine: positiveInteger(file, "lastLine"),
      })),
    })),
    licenseFiles: rows(reviewed, "licenseFiles").map((record) => ({
      ...lockedCrate(record),
      ...pinnedFile(record),
    })),
    rustLibrary: {
      channel: text(library, "channel"),
      copyrightLibrarySha256: text(library, "copyrightLibrarySha256"),
      components: rows(library, "components").map((record) => ({
        name: text(record, "name"),
        version: text(record, "version"),
        license: text(record, "license"),
        files: upstream(record),
      })),
    },
  };
}
